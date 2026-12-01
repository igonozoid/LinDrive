//! Persistent metadata (SQLite): the local tree, cached chunks, pending deletions and
//! sync tokens. Not thread-safe by itself; [`crate::vfs::Vfs`] wraps it in a mutex.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::error::Result;
use crate::model::{
    Entry, FIRST_DYNAMIC_INO, Ino, Kind, LocalState, MY_DRIVE_INO, MY_DRIVE_NAME, ROOT_INO,
    SHARED_DRIVES_INO, SHARED_DRIVES_NAME,
};

const SCHEMA_VERSION: i64 = 1;

const COLUMNS: &str = "ino, parent, name, kind, remote_id, remote_parent, mime, size, mtime_ns, md5, revision, \
    base_revision, state, meta_dirty, content_gen, upload_after_ns, pinned, complete, last_access_ns, drive_id, \
    web_link, shortcut_target, can_edit, error";

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 {
            conn.execute_batch(
                "BEGIN;
                CREATE TABLE entries (
                    ino INTEGER PRIMARY KEY,
                    parent INTEGER,
                    name TEXT NOT NULL,
                    kind INTEGER NOT NULL,
                    remote_id TEXT UNIQUE,
                    remote_parent TEXT,
                    mime TEXT NOT NULL DEFAULT '',
                    size INTEGER NOT NULL DEFAULT 0,
                    mtime_ns INTEGER NOT NULL DEFAULT 0,
                    md5 TEXT,
                    revision TEXT,
                    base_revision TEXT,
                    state INTEGER NOT NULL DEFAULT 0,
                    meta_dirty INTEGER NOT NULL DEFAULT 0,
                    content_gen INTEGER NOT NULL DEFAULT 0,
                    upload_after_ns INTEGER,
                    pinned INTEGER NOT NULL DEFAULT 0,
                    complete INTEGER NOT NULL DEFAULT 0,
                    last_access_ns INTEGER NOT NULL DEFAULT 0,
                    drive_id TEXT,
                    web_link TEXT,
                    shortcut_target TEXT,
                    can_edit INTEGER NOT NULL DEFAULT 1,
                    error TEXT
                );
                CREATE UNIQUE INDEX entries_parent_name ON entries(parent, name) WHERE parent IS NOT NULL;
                CREATE INDEX entries_remote_parent ON entries(remote_parent);
                CREATE TABLE chunks (
                    ino INTEGER NOT NULL REFERENCES entries(ino) ON DELETE CASCADE,
                    idx INTEGER NOT NULL,
                    PRIMARY KEY (ino, idx)
                ) WITHOUT ROWID;
                CREATE TABLE tombstones (remote_id TEXT PRIMARY KEY);
                CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                COMMIT;",
            )?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        let store = Self { conn };
        store.ensure_virtual_roots()?;
        Ok(store)
    }

    fn ensure_virtual_roots(&self) -> Result<()> {
        for (ino, parent, name) in [
            (ROOT_INO, None, ""),
            (MY_DRIVE_INO, Some(ROOT_INO), MY_DRIVE_NAME),
            (SHARED_DRIVES_INO, Some(ROOT_INO), SHARED_DRIVES_NAME),
        ] {
            if self.get(ino)?.is_none() {
                let mut e = Entry::new(ino, parent, name, Kind::Dir);
                e.complete = true;
                self.insert(&e)?;
            }
        }
        Ok(())
    }

    pub fn transaction<T>(&mut self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn alloc_ino(&self) -> Result<Ino> {
        let max: Option<i64> = self
            .conn
            .query_row("SELECT MAX(ino) FROM entries", [], |r| r.get(0))?;
        let next = max.map_or(FIRST_DYNAMIC_INO, |m| {
            (m.unsigned_abs() + 1).max(FIRST_DYNAMIC_INO)
        });
        Ok(next)
    }

    pub fn insert(&self, e: &Entry) -> Result<()> {
        self.conn.execute(
            &format!("INSERT INTO entries ({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)"),
            params![
                to_sql_ino(e.ino), e.parent.map(to_sql_ino), e.name, e.kind.as_i64(), e.remote_id, e.remote_parent,
                e.mime, to_sql_u64(e.size), e.mtime_ns, e.md5, e.revision, e.base_revision, e.state.as_i64(),
                e.meta_dirty, e.content_gen, e.upload_after_ns, e.pinned, e.complete, e.last_access_ns,
                e.drive_id, e.web_link, e.shortcut_target, e.can_edit, e.error
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, e: &Entry) -> Result<()> {
        self.conn.execute(
            "UPDATE entries SET parent=?2, name=?3, kind=?4, remote_id=?5, remote_parent=?6, mime=?7, size=?8,
                mtime_ns=?9, md5=?10, revision=?11, base_revision=?12, state=?13, meta_dirty=?14, content_gen=?15,
                upload_after_ns=?16, pinned=?17, complete=?18, last_access_ns=?19, drive_id=?20, web_link=?21,
                shortcut_target=?22, can_edit=?23, error=?24
             WHERE ino=?1",
            params![
                to_sql_ino(e.ino), e.parent.map(to_sql_ino), e.name, e.kind.as_i64(), e.remote_id, e.remote_parent,
                e.mime, to_sql_u64(e.size), e.mtime_ns, e.md5, e.revision, e.base_revision, e.state.as_i64(),
                e.meta_dirty, e.content_gen, e.upload_after_ns, e.pinned, e.complete, e.last_access_ns,
                e.drive_id, e.web_link, e.shortcut_target, e.can_edit, e.error
            ],
        )?;
        Ok(())
    }

    pub fn delete(&self, ino: Ino) -> Result<()> {
        self.conn
            .execute("DELETE FROM entries WHERE ino=?1", [to_sql_ino(ino)])?;
        Ok(())
    }

    pub fn get(&self, ino: Ino) -> Result<Option<Entry>> {
        self.one(
            &format!("SELECT {COLUMNS} FROM entries WHERE ino=?1"),
            params![to_sql_ino(ino)],
        )
    }

    pub fn by_remote_id(&self, id: &str) -> Result<Option<Entry>> {
        self.one(
            &format!("SELECT {COLUMNS} FROM entries WHERE remote_id=?1"),
            params![id],
        )
    }

    pub fn child(&self, parent: Ino, name: &str) -> Result<Option<Entry>> {
        self.one(
            &format!("SELECT {COLUMNS} FROM entries WHERE parent=?1 AND name=?2"),
            params![to_sql_ino(parent), name],
        )
    }

    pub fn children(&self, parent: Ino) -> Result<Vec<Entry>> {
        self.many(
            &format!("SELECT {COLUMNS} FROM entries WHERE parent=?1 ORDER BY name"),
            params![to_sql_ino(parent)],
        )
    }

    pub fn has_children(&self, parent: Ino) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM entries WHERE parent=?1",
            [to_sql_ino(parent)],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Entries whose parent is unknown but whose cloud parent is now present.
    pub fn attachable_orphans(&self) -> Result<Vec<(Entry, Ino)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {}, p.ino FROM entries e JOIN entries p ON p.remote_id = e.remote_parent
             WHERE e.parent IS NULL AND e.ino <> ?1",
            COLUMNS
                .split(", ")
                .map(|c| format!("e.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        let rows = stmt.query_map([to_sql_ino(ROOT_INO)], |r| {
            let e = row_to_entry(r)?;
            let p: i64 = r.get(24)?;
            Ok((e, p.unsigned_abs()))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Files whose content must be uploaded (in any order) and directories to create.
    pub fn pending_content(&self) -> Result<Vec<Entry>> {
        self.many(
            &format!(
                "SELECT {COLUMNS} FROM entries WHERE state<>?1 AND parent IS NOT NULL ORDER BY ino"
            ),
            params![LocalState::Clean.as_i64()],
        )
    }

    pub fn meta_dirty(&self) -> Result<Vec<Entry>> {
        self.many(&format!("SELECT {COLUMNS} FROM entries WHERE meta_dirty=1 AND remote_id IS NOT NULL ORDER BY ino"), [])
    }

    pub fn pinned(&self) -> Result<Vec<Entry>> {
        self.many(
            &format!("SELECT {COLUMNS} FROM entries WHERE pinned=1 ORDER BY ino"),
            [],
        )
    }

    pub fn with_errors(&self) -> Result<Vec<Entry>> {
        self.many(
            &format!("SELECT {COLUMNS} FROM entries WHERE error IS NOT NULL ORDER BY ino"),
            [],
        )
    }

    /// Clean files with something in the cache, least recently used first.
    pub fn eviction_candidates(&self) -> Result<Vec<Entry>> {
        self.many(
            &format!(
                "SELECT {COLUMNS} FROM entries e WHERE kind=?1 AND state=?2
                 AND (complete=1 OR EXISTS (SELECT 1 FROM chunks c WHERE c.ino=e.ino))
                 ORDER BY last_access_ns"
            ),
            params![Kind::File.as_i64(), LocalState::Clean.as_i64()],
        )
    }

    pub fn count_by_state(&self) -> Result<(u64, u64)> {
        let pending: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM entries WHERE (state<>0 OR meta_dirty=1) AND parent IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let tomb: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tombstones", [], |r| r.get(0))?;
        Ok((pending.unsigned_abs(), tomb.unsigned_abs()))
    }

    // --- chunks -----------------------------------------------------------------------

    pub fn add_chunk(&self, ino: Ino, idx: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO chunks (ino, idx) VALUES (?1, ?2)",
            params![to_sql_ino(ino), to_sql_u64(idx)],
        )?;
        Ok(())
    }

    pub fn has_chunk(&self, ino: Ino, idx: u64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM chunks WHERE ino=?1 AND idx=?2",
                params![to_sql_ino(ino), to_sql_u64(idx)],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn chunk_count(&self, ino: Ino) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE ino=?1",
            [to_sql_ino(ino)],
            |r| r.get(0),
        )?;
        Ok(n.unsigned_abs())
    }

    pub fn clear_chunks(&self, ino: Ino) -> Result<()> {
        self.conn
            .execute("DELETE FROM chunks WHERE ino=?1", [to_sql_ino(ino)])?;
        Ok(())
    }

    // --- tombstones (cloud deletions to perform) ----------------------------------------

    pub fn add_tombstone(&self, remote_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO tombstones (remote_id) VALUES (?1)",
            [remote_id],
        )?;
        Ok(())
    }

    pub fn tombstones(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT remote_id FROM tombstones")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn remove_tombstone(&self, remote_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM tombstones WHERE remote_id=?1", [remote_id])?;
        Ok(())
    }

    // --- key/value --------------------------------------------------------------------

    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // --- helpers ----------------------------------------------------------------------

    fn one(&self, sql: &str, p: impl rusqlite::Params) -> Result<Option<Entry>> {
        Ok(self.conn.query_row(sql, p, row_to_entry).optional()?)
    }

    fn many(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Entry>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(p, row_to_entry)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

fn to_sql_ino(ino: Ino) -> i64 {
    i64::try_from(ino).unwrap_or(i64::MAX)
}

fn to_sql_u64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn row_to_entry(r: &Row<'_>) -> rusqlite::Result<Entry> {
    let ino: i64 = r.get(0)?;
    let parent: Option<i64> = r.get(1)?;
    let size: i64 = r.get(7)?;
    Ok(Entry {
        ino: ino.unsigned_abs(),
        parent: parent.map(i64::unsigned_abs),
        name: r.get(2)?,
        kind: Kind::from_i64(r.get(3)?),
        remote_id: r.get(4)?,
        remote_parent: r.get(5)?,
        mime: r.get(6)?,
        size: size.unsigned_abs(),
        mtime_ns: r.get(8)?,
        md5: r.get(9)?,
        revision: r.get(10)?,
        base_revision: r.get(11)?,
        state: LocalState::from_i64(r.get(12)?),
        meta_dirty: r.get(13)?,
        content_gen: r.get(14)?,
        upload_after_ns: r.get(15)?,
        pinned: r.get(16)?,
        complete: r.get(17)?,
        last_access_ns: r.get(18)?,
        drive_id: r.get(19)?,
        web_link: r.get(20)?,
        shortcut_target: r.get(21)?,
        can_edit: r.get(22)?,
        error: r.get(23)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_roots_exist() {
        let s = Store::open_in_memory().unwrap();
        let names: Vec<_> = s
            .children(ROOT_INO)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            names,
            vec![SHARED_DRIVES_NAME.to_owned(), MY_DRIVE_NAME.to_owned()]
        );
    }

    #[test]
    fn insert_get_update_delete() {
        let s = Store::open_in_memory().unwrap();
        let ino = s.alloc_ino().unwrap();
        assert_eq!(ino, FIRST_DYNAMIC_INO);
        let mut e = Entry::new(ino, Some(MY_DRIVE_INO), "a.txt", Kind::File);
        e.remote_id = Some("r1".into());
        s.insert(&e).unwrap();
        assert_eq!(s.get(ino).unwrap().unwrap(), e);
        assert_eq!(s.by_remote_id("r1").unwrap().unwrap().ino, ino);
        e.size = 42;
        s.update(&e).unwrap();
        assert_eq!(s.child(MY_DRIVE_INO, "a.txt").unwrap().unwrap().size, 42);
        s.add_chunk(ino, 3).unwrap();
        assert!(s.has_chunk(ino, 3).unwrap());
        s.delete(ino).unwrap();
        assert!(s.get(ino).unwrap().is_none());
        assert_eq!(
            s.chunk_count(ino).unwrap(),
            0,
            "chunks are deleted with the entry"
        );
    }

    #[test]
    fn duplicate_names_are_rejected() {
        let s = Store::open_in_memory().unwrap();
        s.insert(&Entry::new(20, Some(MY_DRIVE_INO), "x", Kind::File))
            .unwrap();
        assert!(
            s.insert(&Entry::new(21, Some(MY_DRIVE_INO), "x", Kind::File))
                .is_err()
        );
    }
}
