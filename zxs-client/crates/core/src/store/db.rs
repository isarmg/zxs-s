use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::domain::{
    ContainerId, InterruptedCheckout, LocalPath, Result, Track, VersionNum, invalid,
};

const SCHEMA_VERSION: u32 = 2;
const SCHEMA: &str = "
CREATE TABLE tracks(key TEXT PRIMARY KEY, data TEXT NOT NULL) STRICT;
CREATE UNIQUE INDEX tracks_container ON tracks(json_extract(data, '$.container_id'));
CREATE TABLE interrupted_checkout(id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, data TEXT NOT NULL) STRICT;";

fn index_version(connection: &Connection) -> Result<Option<u32>> {
    Ok(connection.query_row(
        "SELECT CASE WHEN user_version = 0 AND NOT EXISTS (SELECT 1 FROM sqlite_schema)
                 THEN NULL ELSE user_version END FROM pragma_user_version",
        [],
        |row| row.get(0),
    )?)
}

fn unsupported_index() -> crate::domain::Error {
    invalid("工作区索引版本不受支持，请选择一个新工作区并重新检出；原文件未更改")
}

fn open_index(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    #[cfg(windows)]
    {
        Connection::open_with_flags_and_vfs(path, flags, "win32-longpath")
    }
    #[cfg(not(windows))]
    Connection::open_with_flags(path, flags)
}

pub struct Db(Connection);

impl Db {
    pub fn read_only(path: &Path) -> Result<Option<Self>> {
        match path.metadata() {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "workspace index must be a regular file: {}",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let connection = open_index(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        match index_version(&connection)? {
            Some(SCHEMA_VERSION) => Ok(Some(Self(connection))),
            None => Ok(None),
            _ => Err(unsupported_index()),
        }
    }

    pub fn begin_read(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self.0.unchecked_transaction()?)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let connection = open_index(path, OpenFlags::default())?;
        match index_version(&connection)? {
            Some(SCHEMA_VERSION) => {}
            None => {
                connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
                let tx = connection.unchecked_transaction()?;
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            _ => return Err(unsupported_index()),
        }
        connection.pragma_update(None, "synchronous", "FULL")?;
        Ok(Self(connection))
    }

    pub fn track(&self, path: &LocalPath) -> Result<Option<Track>> {
        self.one("SELECT data FROM tracks WHERE key=?1", [path.key()])
    }

    pub fn occupant(&self, path: &LocalPath, id: &ContainerId) -> Result<Option<ContainerId>> {
        self.one(
            "SELECT json_quote(json_extract(data,'$.container_id')) FROM tracks
             WHERE key=?1 AND json_extract(data,'$.container_id')<>?2",
            params![path.key(), id.as_str()],
        )
    }

    pub fn reserved_paths(&self, scope: &LocalPath) -> Result<BTreeSet<String>> {
        let (filter, args) = if scope.is_root() {
            ("", Vec::new())
        } else {
            // An outer tracked directory or interrupted checkout can block the entire scope.
            let ancestors: Vec<_> =
                std::iter::successors(Some(scope.clone()), LocalPath::parent).collect();
            let key = scope.as_str();
            (
                "WHERE key IN (SELECT value FROM json_each(?1)) OR (key>=?2 AND key<?3)",
                vec![json(&ancestors)?, format!("{key}/"), format!("{key}0")],
            )
        };
        let sql = format!("WITH reserved(key) AS (SELECT key FROM tracks UNION ALL SELECT key FROM interrupted_checkout)
                           SELECT key FROM reserved {filter}");
        let mut query = self.0.prepare_cached(&sql)?;
        let rows = query.query_map(rusqlite::params_from_iter(args), |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn track_for_container(&self, id: &ContainerId) -> Result<Option<Track>> {
        self.one(
            "SELECT data FROM tracks WHERE json_extract(data, '$.container_id')=?1",
            [id.as_str()],
        )
    }

    pub fn is_bundle(&self, id: &ContainerId, version: VersionNum, hash: &str) -> Result<bool> {
        let sql = "SELECT 1 FROM tracks WHERE json_extract(data,'$.container_id')=?1
                   AND json_extract(data,'$.version')=?2 AND json_extract(data,'$.remote_blake3')=?3
                   AND json_extract(data,'$.snapshot.kind')='bundle' AND json_extract(data,'$.restored_from') IS NULL";
        let parameters = params![id.as_str(), version.get(), hash];
        Ok(self.0.prepare_cached(sql)?.exists(parameters)?)
    }

    pub fn bind_container(&self, id: &ContainerId, endpoint: &str) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "UPDATE tracks SET data=json_set(data,'$.endpoint',?2,'$.remote_missing',json('false'))
             WHERE json_extract(data,'$.container_id')=?1
             AND (json_extract(data,'$.endpoint')<>?2 OR json_extract(data,'$.remote_missing'))",
            params![id.as_str(), endpoint],
        )?;
        tx.execute(
            "UPDATE interrupted_checkout SET data=json_remove(json_set(data,'$.endpoint',?2),'$.remote_missing')
             WHERE id=?1 AND (json_extract(data,'$.endpoint')<>?2 OR json_extract(data,'$.remote_missing'))",
            params![id.as_str(), endpoint],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn one<T: DeserializeOwned>(&self, sql: &str, params: impl Params) -> Result<Option<T>> {
        let json = self
            .0
            .prepare_cached(sql)?
            .query_row(params, |row| row.get::<_, String>(0))
            .optional()?;
        Ok(json.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub fn all_tracks(&self) -> Result<Vec<Track>> {
        self.all("SELECT data FROM tracks ORDER BY key", [])
    }

    pub fn has_tracks(&self) -> Result<bool> {
        Ok(self.0.prepare("SELECT 1 FROM tracks")?.exists([])?)
    }

    pub fn tracks_in(&self, directory: &LocalPath) -> Result<Vec<Track>> {
        self.in_directory(directory, "data")
    }

    pub fn reconciliation_candidates(
        &self,
        folder: &LocalPath,
        endpoint: &str,
    ) -> Result<BTreeMap<ContainerId, (LocalPath, bool)>> {
        let sql = "SELECT json_array(json_extract(data,'$.container_id'),
                   json_array(json_extract(data,'$.path'),data->'remote_missing')) FROM tracks
                   WHERE json_extract(data,'$.endpoint')=?1";
        let records = if folder.is_root() {
            self.all(sql, [endpoint])?
        } else {
            // A custom local path does not identify the file's last remote directory.
            let key = folder.key();
            self.all(
                &format!(
                    "{sql} AND json_extract(data,'$.mirrored') AND (key=?2 OR (key>=?3 AND key<?4))"
                ),
                params![endpoint, key, format!("{key}/"), format!("{key}0")],
            )?
        };
        Ok(records.into_iter().collect())
    }

    pub fn manifest_roots(
        &self,
        key: &str,
        ids: &[&ContainerId],
    ) -> Result<Vec<(LocalPath, bool)>> {
        self.all(
            "SELECT json_array(key, json(iif(file,'true','false'))) FROM (
                SELECT key, data->>'container_id' AS id, data->>'$.snapshot.kind'='file' AS file FROM tracks
                UNION ALL SELECT key,id,0 FROM interrupted_checkout)
             WHERE ?1='' OR key=?1 OR (key>=?2 AND key<?3) OR id IN (SELECT value FROM json_each(?4))",
            params![key, format!("{key}/"), format!("{key}0"), json(&ids)?],
        )
    }

    pub fn track_paths_in(&self, directory: &LocalPath) -> Result<Vec<LocalPath>> {
        self.in_directory(directory, "json_quote(json_extract(data,'$.path'))")
    }

    pub fn child_tracks(&self, directory: &LocalPath) -> Result<Vec<Track>> {
        if directory.is_root() {
            return self.all(
                "SELECT data FROM tracks WHERE instr(key, '/')=0 ORDER BY key",
                [],
            );
        }
        let key = directory.key();
        self.all(
            "SELECT data FROM tracks WHERE key>=?1 AND key<?2
             AND instr(substr(key, length(?1)+1), '/')=0 ORDER BY key",
            params![format!("{key}/"), format!("{key}0")],
        )
    }

    fn in_directory<T: DeserializeOwned>(
        &self,
        directory: &LocalPath,
        column: &str,
    ) -> Result<Vec<T>> {
        let select = format!("SELECT {column} FROM tracks");
        if directory.is_root() {
            return self.all(&format!("{select} ORDER BY key"), []);
        }
        let key = directory.key();
        self.all(
            &format!("{select} WHERE key=?1 OR (key>=?2 AND key<?3)"),
            params![key, format!("{key}/"), format!("{key}0")],
        )
    }

    pub fn overlapping_path(
        &self,
        path: &LocalPath,
        except: Option<&ContainerId>,
    ) -> Result<Option<LocalPath>> {
        let excluded = except.map_or("", ContainerId::as_str);
        let key = path.key();
        for candidate in std::iter::successors(Some(path.clone()), LocalPath::parent) {
            let found = self.one(
                "SELECT json_quote(json_extract(data,'$.path')) FROM (
                   SELECT data FROM tracks WHERE key=?1
                   UNION ALL
                   SELECT data FROM interrupted_checkout WHERE key=?1)
                 WHERE ?1<>?3 OR json_extract(data,'$.container_id')<>?2 LIMIT 1",
                params![candidate.key(), excluded, key],
            )?;
            if found.is_some() {
                return Ok(found);
            }
        }
        if path.is_root() {
            return self.one(
                "SELECT json_quote(json_extract(data,'$.path')) FROM (
                   SELECT data FROM tracks UNION ALL SELECT data FROM interrupted_checkout)
                 WHERE json_extract(data,'$.container_id')<>?1 LIMIT 1",
                [excluded],
            );
        }
        self.one(
            "SELECT json_quote(json_extract(data,'$.path')) FROM (
               SELECT data FROM tracks WHERE key>=?1 AND key<?2
               UNION ALL SELECT data FROM interrupted_checkout WHERE key>=?1 AND key<?2)
             WHERE json_extract(data,'$.container_id')<>?3 LIMIT 1",
            params![format!("{key}/"), format!("{key}0"), excluded],
        )
    }
    pub fn interrupted_checkout(&self, id: &ContainerId) -> Result<Option<InterruptedCheckout>> {
        self.one(
            "SELECT data FROM interrupted_checkout WHERE id=?1",
            [id.as_str()],
        )
    }

    pub fn all_checkouts(&self) -> Result<Vec<InterruptedCheckout>> {
        let sql = "SELECT json_set(c.data,'$.remote_missing',json(iif(c.data->>'remote_missing' OR t.data->>'remote_missing','true','false')))
                   FROM interrupted_checkout c LEFT JOIN tracks t ON json_extract(t.data,'$.container_id')=c.id ORDER BY c.key";
        self.all(sql, [])
    }

    pub fn mark_checkout_missing(&self, id: &ContainerId, endpoint: &str) -> Result<()> {
        let sql =
            "UPDATE interrupted_checkout SET data=json_set(data,'$.remote_missing',json('true'))
                   WHERE id=?1 AND json_extract(data,'$.endpoint')=?2";
        self.0.execute(sql, params![id.as_str(), endpoint])?;
        Ok(())
    }

    pub fn start_checkout(&self, checkout: &InterruptedCheckout) -> Result<()> {
        self.0.execute(
            "INSERT INTO interrupted_checkout VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET key=excluded.key,data=excluded.data",
            params![checkout.container_id.as_str(), checkout.path.key(), json(checkout)?],
        )?;
        Ok(())
    }

    fn all<T: DeserializeOwned>(&self, sql: &str, parameters: impl Params) -> Result<Vec<T>> {
        let mut statement = self.0.prepare_cached(sql)?;
        let rows = statement.query_map(parameters, |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn save_track(&self, track: &Track, replaced: Option<&LocalPath>) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let key = track.path.key();
        if let Some(previous) = replaced.filter(|previous| previous.key() != key) {
            tx.execute("DELETE FROM tracks WHERE key=?1", [previous.key()])?;
        }
        tx.execute(
            "INSERT INTO tracks VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
            params![key, json(track)?],
        )?;
        tx.execute(
            "DELETE FROM interrupted_checkout WHERE id=?1",
            [track.container_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn relocate(&self, old: &LocalPath, track: &Track) -> Result<()> {
        self.0.execute(
            "UPDATE tracks SET key=?1,data=?2 WHERE key=?3",
            params![track.path.key(), json(track)?, old.key()],
        )?;
        Ok(())
    }

    pub fn forget(&self, path: &LocalPath, expected: Option<&ContainerId>) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let ids: Vec<ContainerId> = self.all(
            "SELECT json_quote(json_extract(data,'$.container_id')) FROM tracks WHERE key=?1
             UNION SELECT json_quote(id) FROM interrupted_checkout WHERE key=?1",
            [path.key()],
        )?;
        let [id] = ids.as_slice() else {
            return Err(invalid(
                "the local path does not identify one tracked container",
            ));
        };
        if expected.is_some_and(|expected| expected != id) {
            return Err(invalid("本地追踪对象已更换，请刷新工作区后重试"));
        }
        // An interrupted mirror move can reserve both the original and the new path.
        tx.execute(
            "DELETE FROM tracks WHERE json_extract(data,'$.container_id')=?1",
            [id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM interrupted_checkout WHERE id=?1",
            [id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remote_missing(&self, path: &LocalPath, missing: bool) -> Result<()> {
        self.0.execute(
            "UPDATE tracks SET data=json_set(data,'$.remote_missing',json(?2)) WHERE key=?1",
            params![path.key(), if missing { "true" } else { "false" }],
        )?;
        Ok(())
    }
}

fn json(data: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(data)?)
}

#[cfg(test)]
mod tests {
    use super::{Db, OpenFlags, SCHEMA, SCHEMA_VERSION, open_index};
    use crate::{
        domain::{Error, InterruptedCheckout, LocalPath, Result},
        store::layout::TempDir,
    };

    #[test]
    fn scoped_reservations_include_ancestors_and_exclude_neighbor_prefixes() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir())?;
        let db = Db::open(&temporary.child("workspace.sqlite"))?;
        for path in [
            "disk/中",
            "disk/中/Target",
            "disk/中/Target/a",
            "disk/中/Target-old",
            "disk/中/target",
        ] {
            db.0.execute("INSERT INTO tracks VALUES(?1,'{}')", [path])?;
        }
        for (id, path) in [
            ("1", "disk"),
            ("2", "disk/中/Target/a"),
            ("3", "disk/中/Target/sub/b"),
            ("4", "other"),
        ] {
            db.0.execute(
                "INSERT INTO interrupted_checkout VALUES(?1,?2,'{}')",
                [id, path],
            )?;
        }
        let scoped = db.reserved_paths(&LocalPath::parse("disk/中/Target")?)?;
        assert_eq!(
            scoped.into_iter().collect::<Vec<_>>(),
            [
                "disk",
                "disk/中",
                "disk/中/Target",
                "disk/中/Target/a",
                "disk/中/Target/sub/b"
            ]
        );
        assert_eq!(db.reserved_paths(&LocalPath::parse(".")?)?.len(), 8);
        Ok(())
    }

    #[test]
    fn interrupted_availability_defaults_to_live_and_clears_when_rebound() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir().canonicalize()?)?;
        let index = Db::open(&temporary.child("workspace.sqlite"))?;
        let endpoint = "http://127.0.0.1:7738";
        let checkout: InterruptedCheckout = serde_json::from_value(serde_json::json!({
            "path": "disk1/report.txt", "container_id": "a".repeat(32),
            "version": 1, "endpoint": endpoint, "kind": "file"
        }))?;
        assert!(!checkout.remote_missing);
        index.start_checkout(&checkout)?;
        assert!(!index.all_checkouts()?[0].remote_missing);
        index.mark_checkout_missing(&checkout.container_id, endpoint)?;
        assert!(index.all_checkouts()?[0].remote_missing);
        index.bind_container(&checkout.container_id, endpoint)?;
        assert!(!index.all_checkouts()?[0].remote_missing);
        Ok(())
    }

    #[test]
    fn an_uncommitted_initial_schema_is_not_an_incompatible_index() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir().canonicalize()?)?;
        let index = temporary.child("workspace.sqlite");
        let writer = open_index(&index, OpenFlags::default())?;
        writer.execute_batch("PRAGMA journal_mode=WAL;")?;
        let bootstrap = writer.unchecked_transaction()?;
        bootstrap.execute_batch(SCHEMA)?;
        bootstrap.pragma_update(None, "user_version", SCHEMA_VERSION)?;

        assert!(Db::read_only(&index)?.is_none());
        bootstrap.commit()?;
        assert!(Db::read_only(&index)?.is_some());
        Ok(())
    }

    #[test]
    fn an_unversioned_index_with_existing_tables_is_rejected() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir().canonicalize()?)?;
        let index = temporary.child("workspace.sqlite");
        let writer = open_index(&index, OpenFlags::default())?;
        writer.execute_batch("CREATE TABLE previous(value TEXT);")?;

        assert!(matches!(Db::read_only(&index), Err(Error::Invalid(_))));
        assert!(matches!(Db::open(&index), Err(Error::Invalid(_))));
        Ok(())
    }

    #[test]
    fn an_index_with_old_folded_keys_is_rejected() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir().canonicalize()?)?;
        let index = temporary.child("workspace.sqlite");
        let writer = open_index(&index, OpenFlags::default())?;
        writer.execute_batch(SCHEMA)?;
        writer.pragma_update(None, "user_version", 1)?;

        assert!(matches!(Db::read_only(&index), Err(Error::Invalid(_))));
        assert!(matches!(Db::open(&index), Err(Error::Invalid(_))));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn opens_long_windows_workspace_index_for_reading_and_writing() -> Result<()> {
        let temporary = TempDir::create(&std::env::temp_dir().canonicalize()?)?;
        let segment = "資料".repeat(34);
        let directory = (0..6).fold(temporary.child("workspace"), |path, _| path.join(&segment));
        std::fs::create_dir_all(&directory)?;
        let index = directory.join("workspace.sqlite");
        assert!(index.to_string_lossy().len() > 1040);
        let writer = Db::open(&index)?;
        let reader =
            Db::read_only(&index)?.ok_or_else(|| super::invalid("workspace index is missing"))?;
        let transaction = reader.begin_read()?;
        assert!(writer.all_checkouts()?.is_empty());
        transaction.rollback()?;
        Ok(())
    }
}
