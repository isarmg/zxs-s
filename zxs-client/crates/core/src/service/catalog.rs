use serde::Serialize;
use std::path::Path;

use crate::{
    domain::{
        Blake3Hash, Container, ContainerId, ContainerPage, Detail, FileName, Filter, Folder,
        FolderPath, RecycleFilter, RecyclePage, Result, VersionNum,
    },
    store::{db::Db, layout::Layout},
    transport::Remote,
    zip_bundle::zip_stem,
};

#[derive(Serialize)]
pub struct Classified<T> {
    #[serde(flatten)]
    pub page: T,
    pub bundles: Vec<ContainerId>,
}

#[derive(Serialize)]
pub struct BrowsePage {
    #[serde(flatten)]
    pub(crate) listing: Classified<ContainerPage>,
    pub(crate) folders: Vec<Folder>,
}

pub struct Catalog<'a> {
    remote: &'a Remote,
    index: Option<Db>,
}

impl<'a> Catalog<'a> {
    /// # Errors
    /// Returns an error if the workspace index exists but cannot be read.
    pub fn open(remote: &'a Remote, workspace: &Path) -> Result<Self> {
        let index = Db::read_only(&Layout::index_at(workspace))?;
        Ok(Self { remote, index })
    }

    /// # Errors
    /// Returns an error if the server directory or local tracking records cannot be read.
    pub fn list(&self, filter: &Filter) -> Result<BrowsePage> {
        let folders = match (&filter.folder, &filter.cursor) {
            (Some(parent), None) => self.remote.folders(parent, false)?,
            _ => Vec::new(),
        };
        let page = if !filter.recursive
            && filter.folder.as_ref().map(FolderPath::as_str) == Some("/")
            && filter.cursor.is_none()
            && filter.tag.is_none()
            && filter.limit != Some(0)
        {
            ContainerPage::default()
        } else {
            self.remote.list(filter)?
        };
        let bundles = self.classify(page.containers.iter().map(bundle_fields))?;
        Ok(BrowsePage {
            listing: Classified { page, bundles },
            folders,
        })
    }

    /// # Errors
    /// Returns an error if the container metadata cannot be read.
    pub fn detail(&self, id: &ContainerId) -> Result<Classified<Detail>> {
        let page = self.remote.detail(id)?;
        let bundles = self.classify([bundle_fields(&page.container)])?;
        Ok(Classified { page, bundles })
    }

    /// # Errors
    /// Returns an error if the recycle bin or workspace index cannot be read.
    pub fn recycle(&self, filter: &RecycleFilter) -> Result<Classified<RecyclePage>> {
        let page = self.remote.recycle(filter)?;
        let bundles = self.classify(page.entries.iter().map(|entry| {
            let container = &entry.container;
            (
                &container.container_id,
                &container.name,
                container.latest_version,
                &container.latest_blake3,
            )
        }))?;
        Ok(Classified { page, bundles })
    }

    fn classify<'c>(
        &self,
        containers: impl IntoIterator<
            Item = (&'c ContainerId, &'c FileName, VersionNum, &'c Blake3Hash),
        >,
    ) -> Result<Vec<ContainerId>> {
        let Some(index) = &self.index else {
            return Ok(Vec::new());
        };
        let mut bundles = Vec::new();
        for (id, name, version, hash) in containers {
            if zip_stem(name.as_str()).is_some() && index.is_bundle(id, version, hash.as_str())? {
                bundles.push(id.clone());
            }
        }
        Ok(bundles)
    }
}

fn bundle_fields(container: &Container) -> (&ContainerId, &FileName, VersionNum, &Blake3Hash) {
    (
        &container.container_id,
        &container.name,
        container.latest_version,
        &container.latest_blake3,
    )
}

mod folders;
