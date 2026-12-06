use rusqlite::params;

use super::{
    Db, FIND_PAYLOAD, FIND_RECYCLED, LIST_DESCENDANTS, LIST_FOLDERS, LIST_RECYCLED,
    LOOKUP_CONTAINERS, container_listing, paths, rows,
};
use crate::domain::{
    Container, ContainerCursor, ContainerId, ContainerPage, Detail, Error, FileName, Filter,
    Folder, FolderPage, FolderPath, RecycleCursor, RecycleFilter, RecycleId, RecyclePage, Recycled,
    Result, TagName, Version, VersionNum, invalid,
};

impl Db {
    pub fn container(&self, id: &ContainerId) -> Result<Option<Container>> {
        rows::container(&*self.lock()?, id)
    }

    pub fn payload(
        &self,
        id: &ContainerId,
        version: VersionNum,
    ) -> Result<(FolderPath, FileName, Version)> {
        let read = self.lock()?;
        let parameters = params![id.as_str(), version.get()];
        rows::one(&read, FIND_PAYLOAD, parameters, rows::payload)?
            .ok_or(Error::Missing("container not found"))
    }

    pub fn detail(&self, id: &ContainerId) -> Result<Option<Detail>> {
        let read = self.lock()?;
        let Some(container) = rows::container(&read, id)? else {
            return Ok(None);
        };
        rows::history(&read, container).map(Some)
    }

    pub fn recycled(&self, id: &RecycleId) -> Result<Recycled> {
        rows::one(&*self.lock()?, FIND_RECYCLED, [id.as_str()], rows::recycled)?
            .ok_or(Error::Missing("recycle entry not found"))
    }

    pub fn require_recycle(&self, id: &RecycleId) -> Result<()> {
        self.lock()?
            .prepare_cached("SELECT 1 FROM recycle_bin WHERE id=?1")?
            .exists([id.as_str()])?
            .then_some(())
            .ok_or(Error::Missing("recycle entry not found"))
    }

    pub fn containers(&self, filter: &Filter) -> Result<ContainerPage> {
        if let Some(ids) = &filter.ids {
            return self.lookup_containers(ids, filter);
        }
        if filter.recursive && filter.folder.is_none() {
            return Err(invalid("recursive container listing requires a folder"));
        }
        let folder = filter.folder.as_ref().map_or("/", FolderPath::as_str);
        let direct = filter.folder.is_some() && !filter.recursive;
        let cursor = filter.cursor.as_ref().map(|cursor| cursor.0.as_str());
        let outside = || invalid("cursor does not belong to this directory");
        let range;
        let (first, second) = if direct {
            let name = if let Some(path) = cursor {
                let (parent, name) = path.rsplit_once('/').ok_or_else(outside)?;
                if parent != folder.trim_end_matches('/') || name.is_empty() {
                    return Err(outside());
                }
                name
            } else {
                ""
            };
            (folder, name)
        } else {
            range = paths::descendants(folder);
            let (start, end) = (range.0.as_str(), range.1.as_str());
            if cursor.is_some_and(|path| path <= start || path >= end) {
                return Err(outside());
            }
            (cursor.unwrap_or(start), end)
        };
        let (limit, read_limit) = page_limits(filter.limit)?;
        let parameters = params![
            first,
            second,
            filter.tag.as_ref().map(TagName::as_str),
            filter.q.as_deref(),
            read_limit,
        ];
        let read = self.lock()?;
        let sql = container_listing(&read, filter, limit, direct)?;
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
        let read = self.lock()?;
        let containers = rows::all(&read, LOOKUP_CONTAINERS, [encoded], rows::container_row)?;
        Ok(ContainerPage {
            containers,
            next_cursor: None,
        })
    }

    pub fn folders(&self, parent: &FolderPath, recursive: bool) -> Result<FolderPage> {
        let read = self.lock()?;
        paths::require_folder(&read, parent)?;
        let key = parent.as_str();
        let decode = |row: &rusqlite::Row<'_>| {
            Ok(Folder {
                folder: FolderPath::parse(row.get::<_, String>(0)?)?,
            })
        };
        let folders = if recursive {
            let (start, end) = paths::descendants(key);
            rows::all(&read, LIST_DESCENDANTS, [start, end], decode)?
        } else {
            rows::all(&read, LIST_FOLDERS, [key], decode)?
        };
        Ok(FolderPage { folders })
    }

    pub fn recycle(&self, filter: &RecycleFilter) -> Result<RecyclePage> {
        let (limit, read_limit) = page_limits(filter.limit)?;
        let (at, id) = match &filter.cursor {
            Some(cursor) => (
                i64::try_from(cursor.at).map_err(|_| invalid("invalid recycle cursor time"))?,
                cursor.id.as_str(),
            ),
            None => (i64::MAX, ""),
        };
        let parameters = params![at, id, read_limit];
        let (entries, more) = rows::many(
            &*self.lock()?,
            LIST_RECYCLED,
            parameters,
            limit,
            rows::recycled,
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
}

fn page_limits(requested: Option<u64>) -> Result<(usize, i64)> {
    const MAX_PAGE_SIZE: u64 = 256;
    if requested == Some(0) {
        return Err(invalid("limit must be positive"));
    }
    let items = u16::try_from(requested.unwrap_or(100).min(MAX_PAGE_SIZE)).unwrap_or_default();
    Ok((usize::from(items), i64::from(items) + 1))
}
