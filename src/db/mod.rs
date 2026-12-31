mod notes;
pub use notes::{NoteImage, VideoNote};
mod playback;
pub use playback::{DisplaySettings, PreviewSettings, VideoSettings};
mod queue;
mod selection;
mod videos;

pub use queue::{IndexJob, QueueCounts};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::path::Path;
pub use videos::{FeedQuery, Folder, QueuePage, Sort, VideoCard};

#[derive(Debug)]
pub enum DbError {
    Sql(rusqlite::Error),
    Invalid(&'static str),
}
impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}
impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sql(e) => e.fmt(f),
            Self::Invalid(e) => f.write_str(e),
        }
    }
}
impl std::error::Error for DbError {}
type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedLibraryRoot {
    pub volume_guid: String,
    pub volume_serial: u32,
    pub relative_root: String,
    pub label: String,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    fn validate_files(db_path: &Path) -> Result<()> {
        if db_path != Path::new(":memory:") {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut path = db_path.as_os_str().to_os_string();
                path.push(suffix);
                crate::config::check_output(Path::new(&path))
                    .map_err(|_| DbError::Invalid("Unsafe or inaccessible SQLite file"))?;
            }
        }
        Ok(())
    }

    /// Dedicated reader for a library already initialized by Db::open.
    /// Never migrate, create a missing database or take a writer lock here.
    pub fn open_catalog(db_path: &Path) -> Result<Self> {
        Self::validate_files(db_path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn = Connection::open_with_flags(db_path, flags)?;
        conn.query_row("PRAGMA busy_timeout=5000", params![], |_| Ok(()))?;
        conn.execute("PRAGMA trusted_schema=OFF", params![])?;
        conn.execute("PRAGMA temp_store=MEMORY", params![])?;
        Ok(Self { conn })
    }

    pub fn open(db_path: &Path) -> Result<Self> {
        Self::validate_files(db_path)?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn = Connection::open_with_flags(db_path, flags)?;
        conn.query_row("PRAGMA busy_timeout=5000", params![], |_| Ok(()))?;
        let journal: String =
            conn.query_row("PRAGMA journal_mode=WAL", params![], |row| row.get(0))?;
        if !journal.eq_ignore_ascii_case("wal") && db_path != Path::new(":memory:") {
            return Err(DbError::Invalid("SQLite WAL unavailable"));
        }
        conn.execute("PRAGMA synchronous=NORMAL", params![])?;
        conn.query_row("PRAGMA wal_autocheckpoint=512", params![], |_| Ok(()))?;
        conn.query_row("PRAGMA journal_size_limit=8388608", params![], |_| Ok(()))?;
        conn.execute("PRAGMA foreign_keys=ON", params![])?;
        conn.execute("PRAGMA temp_store=MEMORY", params![])?;
        conn.execute("PRAGMA trusted_schema=OFF", params![])?;
        let version: i64 = conn.query_row("PRAGMA user_version", params![], |row| row.get(0))?;
        match version {
            0 => Self::migrate(&conn)?,
            1 | 2 => {}
            _ => return Err(DbError::Invalid("Unsupported database schema version")),
        }
        if version < 2 {
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
            let version: i64 = tx.query_row("PRAGMA user_version", params![], |row| row.get(0))?;
            if version == 1 {
                for sql in [
                    "ALTER TABLE videos ADD COLUMN listed INTEGER NOT NULL DEFAULT 1 CHECK(listed IN(0,1))",
                    "ALTER TABLE indexer_state ADD COLUMN snapshot_ready INTEGER NOT NULL DEFAULT 0 CHECK(snapshot_ready IN(0,1))",
                    "CREATE INDEX idx_listed_status ON videos(status,id) WHERE listed=1",
                    "CREATE INDEX idx_listed_added ON videos(added_at DESC,id DESC) WHERE listed=1",
                    "CREATE INDEX idx_listed_title ON videos(title_fold,id) WHERE listed=1",
                    "CREATE INDEX idx_listed_dir ON videos(rel_dir,title_fold,id) WHERE listed=1",
                    "PRAGMA user_version=2",
                ] {
                    tx.execute(sql, params![])?;
                }
            }
            tx.commit()?;
        }
        // Additive and compatible with existing version 2 clients. A folder
        // with thousands of files must not sort every row for a single page.
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_listed_dir_added
             ON videos(rel_dir,added_at DESC,id DESC) WHERE listed=1",
            params![],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_progress_recent
             ON playback_progress(updated_at DESC,video_id DESC) WHERE position_ms>0",
            params![],
        )?;
        notes::prepare(&conn)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS video_sources(
                video_id INTEGER PRIMARY KEY REFERENCES videos(id) ON DELETE CASCADE,
                size_bytes INTEGER NOT NULL,mtime_unix INTEGER NOT NULL,public_url TEXT NOT NULL)",
            params![],
        )?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS created_folders(rel_dir TEXT PRIMARY KEY NOT NULL)",
            params![],
        )?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS recycled(video_id INTEGER PRIMARY KEY REFERENCES videos(id) ON DELETE CASCADE)",
            params![],
        )?;
        videos::prepare_sorting(&conn)?;
        Ok(Self { conn })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        // These statements have no external inputs. SQLite PRAGMAs do not accept placeholders.
        for statement in [
            "CREATE TABLE IF NOT EXISTS library_root (
                id INTEGER PRIMARY KEY CHECK(id=1), volume_guid TEXT NOT NULL,
                volume_serial INTEGER NOT NULL, relative_root TEXT NOT NULL, label TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS videos (
                id INTEGER PRIMARY KEY, rel_path TEXT NOT NULL UNIQUE,
                rel_dir TEXT NOT NULL, title TEXT NOT NULL, title_fold TEXT NOT NULL,
                size_bytes INTEGER NOT NULL CHECK(size_bytes>=0), mtime_unix INTEGER NOT NULL,
                duration_ms INTEGER, thumb_path TEXT, status TEXT NOT NULL
                  CHECK(status IN ('pending','done','failed')),
                error_msg TEXT, added_at INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS playback_progress (
                video_id INTEGER PRIMARY KEY REFERENCES videos(id) ON DELETE CASCADE,
                position_ms INTEGER NOT NULL CHECK(position_ms>=0), updated_at INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS indexer_state (
                id INTEGER PRIMARY KEY CHECK(id=1), user_paused INTEGER NOT NULL CHECK(user_paused IN(0,1)))",
            "INSERT OR IGNORE INTO indexer_state(id,user_paused) VALUES(1,0)",
            "CREATE INDEX IF NOT EXISTS idx_videos_rel_dir ON videos(rel_dir,title_fold,id)",
            "CREATE INDEX IF NOT EXISTS idx_videos_added_at ON videos(added_at DESC,id DESC)",
            "CREATE INDEX IF NOT EXISTS idx_videos_title ON videos(title_fold,id)",
            "CREATE INDEX IF NOT EXISTS idx_videos_status ON videos(status,id)",
            "PRAGMA user_version=1",
        ] { tx.execute(statement,params![])?; }
        tx.commit()?;
        Ok(())
    }

    pub fn library_root(&self) -> Result<Option<SavedLibraryRoot>> {
        Ok(self
            .conn
            .query_row(
                "SELECT volume_guid,volume_serial,relative_root,label FROM library_root WHERE id=1",
                params![],
                |r| {
                    Ok(SavedLibraryRoot {
                        volume_guid: r.get(0)?,
                        volume_serial: r.get(1)?,
                        relative_root: r.get(2)?,
                        label: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    // Relative paths belong to just one root. Never reassign existing history to another volume.
    pub fn save_library_root(&self, root: &SavedLibraryRoot) -> Result<()> {
        if root.volume_guid.is_empty()
            || (!root.relative_root.is_empty() && !valid_relative(&root.relative_root))
        {
            return Err(DbError::Invalid("Invalid volume or relative root"));
        }
        let count=self.conn.execute(
            "INSERT INTO library_root(id,volume_guid,volume_serial,relative_root,label)
             VALUES(1,?1,?2,?3,?4)
             ON CONFLICT(id) DO UPDATE SET label=excluded.label
             WHERE library_root.volume_guid=excluded.volume_guid AND
               library_root.volume_serial=excluded.volume_serial AND library_root.relative_root=excluded.relative_root",
            params![root.volume_guid,root.volume_serial,root.relative_root,root.label])?;
        if count == 0 {
            return Err(DbError::Invalid(
                "This database belongs to another library root",
            ));
        }
        Ok(())
    }
}

pub(crate) fn valid_relative(path: &str) -> bool {
    !path.contains('\0')
        && path
            .split('/')
            .all(|c| !matches!(c, "" | "." | "..") && (!cfg!(windows) || !c.contains(['\\', ':'])))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_scan_preserves_previous_snapshot_and_releases_staging_table() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let initial = db.begin_scan().unwrap();
        initial.add("old.mp4", 9, 1).unwrap();
        assert!(!db.snapshot_ready().unwrap());
        initial.publish().unwrap();
        let old = db.next_pending_job().unwrap().unwrap();
        {
            let partial = db.begin_scan().unwrap();
            partial.add("other.mkv", 42, 5).unwrap();
            db.save_position(old.video_id, 1200).unwrap();
            assert_eq!(db.next_pending_job().unwrap().unwrap().rel_path, "old.mp4");
        }
        let retry = db.begin_scan().unwrap();
        retry.add("old.mp4", 9, 1).unwrap();
        retry.publish().unwrap();
        assert!(db.snapshot_ready().unwrap());
        assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 1);
        assert_eq!(db.position(old.video_id).unwrap(), Some(1200));
    }

    #[test]
    fn connection_settings() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        for (sql, expected) in [
            ("PRAGMA foreign_keys", 1),
            ("PRAGMA synchronous", 1),
            ("PRAGMA busy_timeout", 5000),
            ("PRAGMA user_version", 2),
        ] {
            let actual: i64 = db.conn.query_row(sql, params![], |r| r.get(0)).unwrap();
            assert_eq!(actual, expected);
        }
    }
}
