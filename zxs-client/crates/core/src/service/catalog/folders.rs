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
        Err(invalid(format!("服务器没有登记数据盘 {disk}")))
    }

    /// Finds a file by its exact name in the requested directory.
    ///
    /// # Errors
    /// Returns an error if the server listing cannot be read.
    pub fn find_name(&self, folder: &FolderPath, name: &FileName) -> Result<Option<Container>> {
        let mut filter = Filter {
            folder: Some(folder.clone()),
            q: Some(name.as_str().to_owned()),
            ..Filter::default()
        };
        loop {
            let page = self.list(&filter)?;
            if let Some(container) = page
                .containers
                .into_iter()
                .find(|entry| entry.name == *name && entry.folder == *folder)
            {
                return Ok(Some(container));
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(None);
            };
            filter.cursor = Some(cursor);
        }
    }
}
