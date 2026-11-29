use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::Deserialize;
use serde_json::{Value, json};
use zxs_core::{
    ContainerId, FileName, LocalBundle, LocalPath, Result, Version, VersionNum, invalid,
    media_type, zip_stem,
};

use super::{Connection, Transfer, cache};

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct OpenFile {
    connection: Connection,
    cache: PathBuf,
    id: ContainerId,
    version: Option<VersionNum>,
}

static OPENED: Mutex<Option<(OpenFile, LocalBundle)>> = Mutex::new(None);

pub(super) fn close_bundle(connection: Option<&Connection>) -> Result<()> {
    let mut opened = OPENED.lock().map_err(|_| invalid("目录工作区不可用"))?;
    if connection.is_none_or(|connection| {
        opened
            .as_ref()
            .is_some_and(|(key, _)| &key.connection == connection)
    }) {
        *opened = None;
    }
    Ok(())
}

fn remember_bundle<T>(
    mut key: OpenFile,
    path: &Path,
    version: Version,
    name: FileName,
    read: impl FnOnce(&mut LocalBundle) -> Result<T>,
) -> Result<Option<T>> {
    key.version = Some(version.version);
    let Some(mut bundle) = LocalBundle::open(path, key.id.clone(), version, name)? else {
        return Ok(None);
    };
    let result = read(&mut bundle)?;
    *OPENED.lock().map_err(|_| invalid("目录工作区不可用"))? = Some((key, bundle));
    Ok(Some(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BrowseBundle {
    connection: Connection,
    id: ContainerId,
    version: Option<VersionNum>,
    directory: LocalPath,
    cursor: Option<String>,
    cache: PathBuf,
}

impl BrowseBundle {
    pub(super) fn run(self, transfer: Transfer) -> Result<Value> {
        let key = OpenFile {
            connection: self.connection,
            cache: self.cache,
            id: self.id,
            version: self.version,
        };
        let page = with_bundle(key, transfer, |bundle| {
            bundle.browse(&self.directory, self.cursor.as_deref())
        })?;
        Ok(serde_json::to_value(page)?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OpenMember {
    connection: Connection,
    id: ContainerId,
    version: Option<VersionNum>,
    path: LocalPath,
    cache: PathBuf,
}

impl OpenMember {
    pub(super) fn run(self, transfer: Transfer) -> Result<Value> {
        let members_cache = self.cache.join("bundle-members");
        let key = OpenFile {
            connection: self.connection,
            cache: self.cache,
            id: self.id,
            version: self.version,
        };
        with_bundle(key, transfer, |bundle| {
            let member = bundle.member(&self.path)?;
            let mime = media_type(&member.name);
            let key = member.cache_key.clone();
            let name = member.name.clone();
            let expected = (member.size, None);
            let file = cache::materialize(&members_cache, &key, &name, expected, |path| {
                member.write_new(path).map(Some)
            })?;
            Ok(json!({ "path": file, "type": mime }))
        })
    }
}

fn with_bundle<T>(
    key: OpenFile,
    transfer: Transfer,
    read: impl FnOnce(&mut LocalBundle) -> Result<T>,
) -> Result<T> {
    if key.version.is_some() {
        let mut opened = OPENED.lock().map_err(|_| invalid("目录工作区不可用"))?;
        if let Some((_, bundle)) = opened.as_mut().filter(|(cached, _)| *cached == key) {
            return read(bundle);
        }
    }
    let remote = key.connection.transfer(transfer)?;
    let (container, version) = remote.version(&key.id, key.version)?;
    let name = version.preview_name(&container).clone();
    if zip_stem(name.as_str()).is_none() {
        return Err(invalid("该版本不是目录工作区"));
    }
    let path = cache::document(&remote, &key.cache, &key.id, &version, &name)?;
    remember_bundle(key, &path, version, name, read)?.ok_or_else(|| invalid("该版本不是目录工作区"))
}

impl OpenFile {
    pub(super) fn run(self, transfer: Transfer) -> Result<Value> {
        let remote = self.connection.transfer(transfer)?;
        let (container, version) = remote.version(&self.id, self.version)?;
        let name = version.preview_name(&container);
        let zip = zip_stem(name.as_str()).is_some();
        let mime = media_type(&version.name_at_commit);
        if !zip && (mime.starts_with("video/") || mime.starts_with("audio/")) {
            let (url, authorization) = remote.media_request(&self.id, version.version)?;
            return Ok(
                json!({ "url": url, "headers": { "Authorization": authorization }, "type": mime }),
            );
        }
        let path = cache::document(&remote, &self.cache, &self.id, &version, name)?;
        let mime = media_type(name);
        if zip {
            let name = name.clone();
            if let Some(page) = remember_bundle(self, &path, version, name, |bundle| {
                bundle.browse(&LocalPath::try_from(".".to_owned())?, None)
            })? {
                let mut reply = serde_json::to_value(page)?;
                reply["bundle"] = json!(true);
                return Ok(reply);
            }
        }
        Ok(json!({ "path": path, "type": mime, "bundle": false }))
    }
}
