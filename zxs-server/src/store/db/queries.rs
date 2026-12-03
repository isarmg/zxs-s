use rusqlite::{named_params, params};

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
        let read = self.read()?;
        let tx = read.unchecked_transaction()?;
        let Some(container) = rows::container(&tx, id)? else {
            return Ok(None);
        };
        let versions = rows::versions(&tx, id)?;
        Ok(Some(Detail {
            container,
            versions,
        }))
    }

    pub fn first_version(&self, id: &ContainerId) -> Result<VersionNum> {
        let read = self.read()?;
        let first = read
            .prepare_cached("SELECT min(version) FROM versions WHERE id=?1")?
            .query_row([id.as_str()], |row| row.get(0))?;
        VersionNum::new(first)
    }

    pub fn recycled(&self, id: &RecycleId) -> Result<Recycled> {
        rows::one(&*self.read()?, FIND_RECYCLED, [id.as_str()], rows::recycled)?
            .ok_or(Error::Missing("recycle entry not found"))
    }

    pub fn require_recycle(&self, id: &RecycleId) -> Result<()> {
        self.read()?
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
        let (first, end) = if filter.recursive || filter.folder.is_none() {
            paths::descendants(folder)
        } else {
            (folder.to_owned(), folder.to_owned())
        };
        let cursor = filter.cursor.as_ref();
        let cursor_folder = cursor.map_or(folder, |cursor| cursor.folder.as_str());
        if cursor_folder != folder
            && (cursor_folder < first.as_str() || cursor_folder >= end.as_str())
        {
            return Err(invalid("cursor does not belong to this directory"));
        }
        let (limit, read_limit) = page_limits(filter.limit)?;
        let parameters = named_params![
            ":cursor_folder": cursor_folder,
            ":cursor_name": cursor.map_or("", |c| c.name.as_str()),
            ":cursor_id": cursor.map_or("", |c| c.id.as_str()),
            ":folder": folder,
            ":tag": filter.tag.as_ref().map(TagName::as_str),
            ":keyword": filter.q.as_deref(),
            ":page_limit": read_limit,
            ":desc_start": first,
            ":desc_end": end,
        ];
        let read = self.read()?;
        let sql = container_listing(&read, filter, limit)?;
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
        let key = parent.as_str();
        let decode = |row: &rusqlite::Row<'_>| {
            Ok(Folder {
                folder: FolderPath::parse(row.get::<_, String>(0)?)?,
            })
        };
        let folders = if recursive {
            let (start, end) = paths::descendants(key);
            rows::all(&tx, LIST_DESCENDANTS, [start, end], decode)?
        } else {
            rows::all(&tx, LIST_FOLDERS, [key], decode)?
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
            &*self.read()?,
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

    pub fn check_new_folder(&self, folder: &FolderPath) -> Result<()> {
        paths::folder_target(&*self.read()?, folder, None)
    }

    pub fn has_folder(&self, folder: &FolderPath) -> Result<bool> {
        paths::folder_exists(&*self.read()?, folder)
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
