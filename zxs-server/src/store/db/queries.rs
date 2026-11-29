use rusqlite::params;

use super::{
    Db, FIND_PAYLOAD, FIND_RECYCLED, LIST_DESCENDANTS, LIST_FOLDERS, LIST_RECYCLED,
    LOOKUP_CONTAINERS, SUBTREE_CONTAINERS, container_listing, paths, rows,
};
use crate::domain::{
    Container, ContainerCursor, ContainerId, ContainerPage, Detail, Error, FileName, Filter,
    Folder, FolderPage, FolderPath, RecycleCursor, RecycleFilter, RecycleId, RecyclePage, Recycled,
    Result, Version, VersionNum, invalid, text_key,
};

impl Db {
    pub fn container(&self, id: &ContainerId) -> Result<Option<Container>> {
        rows::container(&*self.read()?, id)
    }

    pub fn payload(
        &self,
        id: &ContainerId,
        version: VersionNum,
    ) -> Result<(FolderPath, FileName, Version)> {
        let read = self.read()?;
        let parameters = params![id.as_str(), version.get()];
        rows::one(&read, FIND_PAYLOAD, parameters, rows::payload)?
            .ok_or(Error::Missing("container not found"))
    }

    pub fn detail(&self, id: &ContainerId) -> Result<Option<Detail>> {
        self.detail_checked(id, |_| Ok(()))
    }

    pub fn detail_checked(
        &self,
        id: &ContainerId,
        check: impl FnOnce(&Container) -> Result<()>,
    ) -> Result<Option<Detail>> {
        let read = self.read()?;
        let tx = read.unchecked_transaction()?;
        let Some(container) = rows::container(&tx, id)? else {
            return Ok(None);
        };
        check(&container)?;
        rows::history(&tx, container).map(Some)
    }

    pub fn recycled(&self, id: &RecycleId) -> Result<Recycled> {
        rows::one(
            &*self.read()?,
            FIND_RECYCLED,
            [id.as_str()],
            rows::from_json,
        )?
        .ok_or(Error::Missing("recycle entry not found"))
    }

    pub fn containers(&self, filter: Filter) -> Result<ContainerPage> {
        if let Some(ids) = &filter.ids {
            return self.lookup_containers(ids, &filter);
        }
        if filter.recursive && filter.folder.is_none() {
            return Err(invalid("recursive container listing requires a folder"));
        }
        let folder = filter
            .folder
            .as_ref()
            .map_or_else(|| "/".into(), FolderPath::key);
        let (first, end) = if filter.recursive || filter.folder.is_none() {
            paths::descendants(&folder)
        } else {
            (folder.clone(), folder.clone())
        };
        let query = filter.q.map(|query| text_key(&query));
        let cursor = filter.cursor.as_ref();
        let cursor_folder = cursor.map(|cursor| cursor.folder.key());
        let cursor_folder = cursor_folder.as_deref().unwrap_or(&folder);
        if cursor_folder != folder
            && (cursor_folder < first.as_str() || cursor_folder >= end.as_str())
        {
            return Err(invalid("cursor does not belong to this directory"));
        }
        let (limit, read_limit) = page_limits(filter.limit);
        let parameters = params![
            cursor_folder,
            cursor.map_or_default(|c| c.name.key()),
            cursor.map_or("", |c| c.id.as_str()),
            folder,
            filter.tag,
            query,
            read_limit,
            first,
            end,
        ];
        let read = self.read()?;
        let sql = container_listing(&read, filter.tag.as_deref())?;
        let (containers, more) = rows::many(&read, sql, parameters, limit, rows::container_row)?;
        let next_cursor = containers
            .last()
            .filter(|_| more)
            .map(ContainerCursor::encode)
            .transpose()?;
        Ok(ContainerPage {
            containers,
            next_cursor,
        })
    }

    fn lookup_containers(&self, ids: &str, filter: &Filter) -> Result<ContainerPage> {
        const MAX_IDS: usize = 100;
        if filter.folder.is_some()
            || filter.recursive
            || filter.q.is_some()
            || filter.tag.is_some()
            || filter.cursor.is_some()
            || filter.limit.is_some()
        {
            return Err(invalid(
                "ids cannot be combined with other container filters",
            ));
        }
        let ids = ids
            .split(',')
            .take(MAX_IDS + 1)
            .map(ContainerId::parse)
            .collect::<Result<Vec<_>>>()?;
        if ids.len() > MAX_IDS {
            return Err(invalid("lookup accepts at most 100 container ids"));
        }
        let encoded = serde_json::to_string(&ids)?;
        let read = self.read()?;
        let containers = rows::all(&read, LOOKUP_CONTAINERS, [encoded], rows::container_row)?;
        Ok(ContainerPage {
            containers,
            next_cursor: None,
        })
    }

    pub fn folders(&self, parent: &FolderPath, recursive: bool) -> Result<FolderPage> {
        let read = self.read()?;
        let tx = read.unchecked_transaction()?;
        paths::require_folder(&tx, parent)?;
        let key = parent.key();
        let (first, last) = paths::descendants(&key);
        let parameters = params![key, first, last];
        let (sql, parameters) = if recursive {
            (LIST_DESCENDANTS, parameters)
        } else {
            (LIST_FOLDERS, &parameters[..1])
        };
        let folders = rows::all(&tx, sql, parameters, |row| {
            Ok(Folder {
                folder: FolderPath::parse(row.get::<_, String>(0)?)?,
            })
        })?;
        Ok(FolderPage { folders })
    }

    pub fn recycle(&self, filter: &RecycleFilter) -> Result<RecyclePage> {
        let (limit, read_limit) = page_limits(filter.limit);
        let (at, id) = match &filter.cursor {
            Some(cursor) => (
                i64::try_from(cursor.at).map_err(|_| invalid("invalid recycle cursor time"))?,
                cursor.id.as_str(),
            ),
            None => (i64::MAX, ""),
        };
        let parameters = params![at, id, read_limit];
        let (entries, more) = rows::many(
            &*self.read()?,
            LIST_RECYCLED,
            parameters,
            limit,
            rows::from_json,
        )?;
        let next_cursor = entries
            .last()
            .filter(|_| more)
            .map(RecycleCursor::encode)
            .transpose()?;
        Ok(RecyclePage {
            entries,
            next_cursor,
        })
    }

    pub fn check_new_folder(&self, folder: &FolderPath) -> Result<()> {
        paths::folder_target(&*self.read()?, folder, None)
    }

    pub fn has_folder(&self, folder: &FolderPath) -> Result<bool> {
        match self.require_folder(folder) {
            Ok(()) => Ok(true),
            Err(Error::Missing(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn subtree_containers(&self, folder: &FolderPath) -> Result<Vec<Container>> {
        let key = folder.key();
        let (first, last) = paths::descendants(&key);
        let read = self.read()?;
        rows::all(
            &read,
            SUBTREE_CONTAINERS,
            [key, first, last],
            rows::container_row,
        )
    }

    // The caller holds a subtree freeze while reusing this container snapshot.
    pub fn frozen_history(&self, container: Container) -> Result<Detail> {
        rows::history(&*self.read()?, container)
    }
}

fn page_limits(requested: Option<u64>) -> (usize, i64) {
    let requested = requested.unwrap_or(100);
    let items = usize::try_from(requested).unwrap_or(usize::MAX);
    // SQLite uses LIMIT -1 when the count cannot be represented by a signed value.
    let read_limit = i64::try_from(requested.saturating_add(1)).unwrap_or(-1);
    (items, read_limit)
}
