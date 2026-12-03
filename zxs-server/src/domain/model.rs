use serde::{Deserialize, Deserializer, Serialize};

use super::{
    Blake3Hash, ContainerCursor, ContainerId, FileName, FolderPath, RecycleCursor, RecycleId,
    SessionToken, TagName, VersionNum, cursor,
};

// Active and archived summaries share the wire fields and differ only in
// whether a folder is present. Separate strict serde types keep that distinction.
macro_rules! define_container_summary {
    ($summary:ident $(, $folder:ident)?) => {
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $summary {
            #[serde(rename = "container_id")]
            pub id: ContainerId,
            $(pub $folder: FolderPath,)?
            pub name: FileName,
            pub tags: Vec<TagName>,
            pub latest_version: VersionNum,
            #[serde(skip_serializing_if = "Option::is_none")]
            pub latest_blake3: Option<Blake3Hash>,
            pub created_at: u64,
            pub updated_at: u64,
        }

        impl $summary {
            pub fn at($($folder: FolderPath,)? name: FileName, meta: ContainerMeta, head: &Version) -> Self {
                Self {
                    id: meta.id,
                    $($folder,)?
                    name,
                    tags: super::sort_tags(meta.tags),
                    latest_version: head.number,
                    latest_blake3: Some(head.blake3.clone()),
                    created_at: meta.created_at,
                    updated_at: meta.updated_at.max(head.created_at),
                }
            }
        }
    };
}

define_container_summary!(Container, folder);
define_container_summary!(ArchivedContainer);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerMeta {
    #[serde(rename = "container_id")]
    pub id: ContainerId,
    pub tags: Vec<TagName>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl Container {
    pub fn metadata(&self) -> ContainerMeta {
        ContainerMeta {
            id: self.id.clone(),
            tags: self.tags.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    #[serde(rename = "version")]
    pub number: VersionNum,
    pub created_at: u64,
    pub name_at_commit: FileName,
    pub size: u64,
    pub blake3: Blake3Hash,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detail {
    pub container: Container,
    pub versions: Vec<Version>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewContainer {
    pub folder: FolderPath,
    pub name: FileName,
    #[serde(default)]
    pub tags: Vec<TagName>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewVersion {
    pub expected_version: VersionNum,
    pub expected_path: FolderPath,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    #[serde(default, deserialize_with = "present")]
    pub expected_path: Option<FolderPath>,
    pub folder: Option<FolderPath>,
    pub name: Option<FileName>,
    pub tags: Option<Vec<TagName>>,
    #[serde(default, deserialize_with = "present")]
    pub expected_tags: Option<Vec<TagName>>,
}

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    pub folder: FolderPath,
    pub name: Option<FileName>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecycleInfo {
    pub recycle_id: RecycleId,
    pub recycled_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recycled {
    pub recycle: RecycleInfo,
    pub container: ArchivedContainer,
}

impl ArchivedContainer {
    pub fn restore(&self, restore: Restore) -> Container {
        Container {
            id: self.id.clone(),
            folder: restore.folder,
            name: restore.name.unwrap_or_else(|| self.name.clone()),
            tags: self.tags.clone(),
            latest_version: self.latest_version,
            latest_blake3: self.latest_blake3.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

impl From<&Container> for ArchivedContainer {
    fn from(container: &Container) -> Self {
        Self {
            id: container.id.clone(),
            name: container.name.clone(),
            tags: container.tags.clone(),
            latest_version: container.latest_version,
            latest_blake3: container.latest_blake3.clone(),
            created_at: container.created_at,
            updated_at: container.updated_at,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filter {
    pub ids: Option<String>,
    pub folder: Option<FolderPath>,
    pub recursive: bool,
    pub tag: Option<TagName>,
    pub q: Option<String>,
    #[serde(deserialize_with = "cursor::decode")]
    pub cursor: Option<ContainerCursor>,
    pub limit: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecycleFilter {
    #[serde(deserialize_with = "cursor::decode")]
    pub cursor: Option<RecycleCursor>,
    pub limit: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ContainerPage {
    pub containers: Vec<Container>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Folder {
    pub folder: FolderPath,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderMove {
    pub from: FolderPath,
    pub to: FolderPath,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prune {
    #[serde(rename = "first_retained_version")]
    pub retain_from: VersionNum,
    #[serde(rename = "expected_latest_version")]
    pub expected_latest: VersionNum,
    #[serde(rename = "expected_first_retained_version")]
    pub expected_first: VersionNum,
}

#[derive(Debug, Serialize)]
pub struct FolderPage {
    pub folders: Vec<Folder>,
}

#[derive(Debug, Serialize)]
pub struct RecyclePage {
    pub entries: Vec<Recycled>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Commit {
    pub container: Container,
    pub version: Version,
}

#[derive(Serialize)]
pub struct Session {
    pub token: SessionToken,
}

pub enum Change {
    Publish {
        commit: Box<Commit>,
    },
    Patch {
        previous: Container,
        container: Container,
    },
    Recycle {
        source: FolderPath,
        entry: Recycled,
    },
    Restore {
        container: Container,
        entry: Recycled,
    },
    Prune {
        container: Container,
        retired_versions: std::ops::Range<VersionNum>,
    },
    CreateFolder {
        folder: FolderPath,
    },
    MoveFolder {
        from: FolderPath,
        to: FolderPath,
    },
    DeleteFolder {
        folder: FolderPath,
    },
    Purge(Recycled),
}

/// Only these formal entries can differ from the last committed index after a crash.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pending {
    Path(FolderPath),
    Prune {
        path: FolderPath,
        container_id: ContainerId,
        retired: std::ops::Range<VersionNum>,
    },
    Archive(RecycleId),
    Transfer(FolderPath, RecycleId),
}

impl Change {
    pub fn pending(&self) -> super::Result<Pending> {
        let location = |c: &Container| c.folder.child(&c.name);
        Ok(match self {
            Self::Publish { commit } => Pending::Path(location(&commit.container)?),
            Self::Patch { previous, .. } => Pending::Path(location(previous)?),
            Self::Prune {
                container,
                retired_versions,
            } => Pending::Prune {
                path: location(container)?,
                container_id: container.id.clone(),
                retired: retired_versions.clone(),
            },
            Self::CreateFolder { folder }
            | Self::DeleteFolder { folder }
            | Self::MoveFolder { from: folder, .. } => Pending::Path(folder.clone()),
            Self::Recycle { source, entry } => {
                Pending::Transfer(source.clone(), entry.recycle.recycle_id.clone())
            }
            Self::Restore { container, entry } => {
                Pending::Transfer(location(container)?, entry.recycle.recycle_id.clone())
            }
            Self::Purge(entry) => Pending::Archive(entry.recycle.recycle_id.clone()),
        })
    }
}

impl Pending {
    pub fn covers(&self, path: &FolderPath) -> bool {
        matches!(self, Self::Path(root) | Self::Transfer(root, _) if std::path::Path::new(path.as_str()).starts_with(root.as_str()))
    }
    pub fn covers_archive(&self, id: &RecycleId) -> bool {
        matches!(self, Self::Archive(item) | Self::Transfer(_, item) if item == id)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ArchivedContainer, Container, ContainerMeta, FileName, FolderPath};
    use crate::domain::Result;

    #[test]
    fn summaries_preserve_wire_fields_and_restore_metadata() -> Result<()> {
        let metadata = json!({
            "container_id": "2026040900112233445566778899aabb",
            "tags": ["work"],
            "created_at": 100,
            "updated_at": 120
        });
        let meta: ContainerMeta = serde_json::from_value(metadata.clone())?;
        let folder = FolderPath::parse("/disk/Plans")?;
        let name = FileName::parse("estimate.pdf")?;
        let v = super::Version {
            number: crate::domain::VersionNum::new(3)?,
            created_at: 110,
            name_at_commit: name.clone(),
            size: 0,
            blake3: crate::domain::Blake3Hash::parse("a".repeat(64))?,
        };
        let live = Container::at(folder.clone(), name.clone(), meta.clone(), &v);
        let archived = ArchivedContainer::at(name, meta, &v);

        let archive_wire = json!({
            "container_id": "2026040900112233445566778899aabb",
            "name": "estimate.pdf",
            "tags": ["work"],
            "latest_version": 3,
            "latest_blake3": v.blake3,
            "created_at": 100,
            "updated_at": 120
        });
        let mut live_wire = archive_wire.clone();
        live_wire["folder"] = json!("/disk/Plans");
        assert_eq!(serde_json::to_value(&archived)?, archive_wire);
        assert_eq!(serde_json::to_value(&live)?, live_wire);
        assert_eq!(serde_json::to_value(live.metadata())?, metadata);

        assert!(serde_json::from_value::<Container>(archive_wire.clone()).is_err());
        assert!(serde_json::from_value::<ArchivedContainer>(live_wire.clone()).is_err());
        assert_eq!(
            serde_json::from_value::<Container>(live_wire.clone())?,
            live
        );
        assert_eq!(
            serde_json::from_value::<ArchivedContainer>(archive_wire)?,
            archived
        );
        live_wire["first_retained_version"] = json!(2);
        assert!(serde_json::from_value::<Container>(live_wire).is_err());

        let restore = super::Restore { folder, name: None };
        assert_eq!(archived.restore(restore), live);
        Ok(())
    }
}
