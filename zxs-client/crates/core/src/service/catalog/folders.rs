use std::collections::BTreeSet;

use crate::domain::{Container, FileName, Filter, FolderPath, Result, invalid};
use crate::transport::Remote;

impl Remote {
    pub(crate) fn check_disk(&self, folder: &FolderPath) -> Result<()> {
        let disk = folder.disk()?;
        let expected = format!("/{disk}");
        if self
            .folders(&FolderPath::root(), false)?
            .iter()
            .any(|folder| folder.folder.as_str() == expected)
        {
            return Ok(());
        }
        Err(invalid(format!("服务器未发现在线数据盘 {disk}")))
    }

    fn container_pages(&self, filter: Filter) -> impl Iterator<Item = Result<Vec<Container>>> {
        let mut next = Some(filter);
        let mut cursors = BTreeSet::new();
        std::iter::from_fn(move || {
            let mut filter = next.take()?;
            Some(self.list(&filter).and_then(|page| {
                if let Some(cursor) = page.next_cursor {
                    if page.containers.is_empty() || !cursors.insert(cursor.clone()) {
                        return Err(invalid("服务器文件清单分页未向前推进"));
                    }
                    filter.cursor = Some(cursor);
                    next = Some(filter);
                }
                Ok(page.containers)
            }))
        })
    }

    pub(in crate::service) fn subtree_pages(
        &self,
        folder: &FolderPath,
    ) -> impl Iterator<Item = Result<Vec<Container>>> {
        self.container_pages(Filter {
            recursive: true,
            folder: Some(folder.clone()),
            ..Filter::default()
        })
    }

    /// Finds a file by its exact name in the requested directory.
    ///
    /// # Errors
    /// Returns an error if the server listing cannot be read.
    pub fn find_name(&self, folder: &FolderPath, name: &FileName) -> Result<Option<Container>> {
        let filter = Filter {
            folder: Some(folder.clone()),
            q: Some(name.as_str().to_owned()),
            ..Filter::default()
        };
        for page in self.container_pages(filter) {
            // Within a folder the server orders names by their original UTF-8 bytes.
            if let Some(container) = page?
                .into_iter()
                .find(|entry| entry.folder == *folder && entry.name >= *name)
            {
                return Ok((container.name == *name).then_some(container));
            }
        }
        Ok(None)
    }
}
