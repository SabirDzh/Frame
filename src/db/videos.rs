use super::{Db, DbError, Result, valid_relative};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
macro_rules! card_sql {
    () => {
        "SELECT v.id,v.rel_path,v.rel_dir,v.title,v.duration_ms,v.thumb_path,v.status,v.error_msg,
                v.added_at,p.position_ms FROM videos v LEFT JOIN playback_progress p ON p.video_id=v.id"
    };
}

// An exclusion affects automatic discovery, never the explicit watch history.
// Starting playback still revalidates the file against the connected root.
macro_rules! filters {
    (feed) => {
        concat!(" WHERE v.listed=1", filters!(search))
    };
    (history) => {
        concat!(
            " WHERE p.position_ms>0
        AND (coalesce(v.duration_ms,0)=0 OR p.position_ms<v.duration_ms)",
            filters!(search)
        )
    };
    (search) => {
        " AND (?1 IS NULL OR v.rel_dir=?1)
           AND (?2 IS NULL OR v.title_fold LIKE ?2 ESCAPE '\\')"
    };
}

#[derive(Debug, Clone, Copy, Default)]
pub enum Sort {
    #[default]
    Added,
    Title,
}
#[derive(Debug, Clone)]
pub struct FeedQuery {
    pub search: String,
    pub rel_dir: Option<String>,
    pub sort: Sort,
    pub continuing: bool,
    pub limit: u32,
    pub offset: u32,
}
impl Default for FeedQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            rel_dir: None,
            sort: Sort::Added,
            continuing: false,
            limit: 100,
            offset: 0,
        }
    }
}
#[derive(Clone, Debug)]
pub struct VideoCard {
    pub id: i64,
    pub rel_path: String,
    pub rel_dir: String,
    pub title: String,
    pub duration_ms: Option<i64>,
    pub thumb_path: Option<String>,
    pub status: String,
    pub error_msg: Option<String>,
    pub added_at: i64,
    pub position_ms: Option<i64>,
}

// A scan may take minutes or pause at any entry. Its private TEMP table
// neither holds a writer lock on the library nor publishes partial pages.
pub(crate) struct ScanBatch<'a>(&'a Db);

impl Drop for ScanBatch<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .conn
            .execute("DROP TABLE IF EXISTS temp.scan_files", params![]);
    }
}

impl ScanBatch<'_> {
    pub(crate) fn add(&self, path: &str, size: i64, mtime: i64) -> Result<()> {
        if !valid_relative(path) {
            return Err(DbError::Invalid("Invalid scan path"));
        }
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        let title = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
        self.0
            .conn
            .prepare_cached("INSERT INTO temp.scan_files VALUES(?1,?2,?3,?4,?5,?6)")?
            .execute(params![path, dir, title, title.to_lowercase(), size, mtime])?;
        Ok(())
    }

    pub(crate) fn publish(self) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.0.conn, TransactionBehavior::Immediate)?;
        // Keep IDs, history and cached results for absent or excluded files.
        // A returning path with the same fingerprint needs no decoding.
        tx.execute(
            "UPDATE videos SET listed=0 WHERE listed=1 AND rel_path NOT IN (SELECT rel_path FROM temp.scan_files)",
            params![],
        )?;
        tx.execute(
            "UPDATE videos SET listed=1 WHERE listed=0 AND rel_path IN (SELECT rel_path FROM temp.scan_files)",
            params![],
        )?;
        tx.execute(
            "INSERT INTO videos(rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,status,added_at)
             SELECT rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,'pending',unixepoch()
             FROM temp.scan_files WHERE true
             ON CONFLICT(rel_path) DO UPDATE SET size_bytes=excluded.size_bytes,
                mtime_unix=excluded.mtime_unix,status='pending',thumb_path=NULL,duration_ms=NULL,error_msg=NULL
             WHERE videos.size_bytes<>excluded.size_bytes OR videos.mtime_unix<>excluded.mtime_unix",
            params![],
        )?;
        tx.execute(
            "UPDATE indexer_state SET snapshot_ready=1 WHERE id=1 AND snapshot_ready=0",
            params![],
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl Db {
    pub(crate) fn begin_scan(&self) -> Result<ScanBatch<'_>> {
        self.conn.execute(
            "CREATE TEMP TABLE scan_files(
                rel_path TEXT NOT NULL UNIQUE, rel_dir TEXT, title TEXT, title_fold TEXT,
                size_bytes INTEGER, mtime_unix INTEGER)",
            params![],
        )?;
        Ok(ScanBatch(self))
    }

    /// mtime_unix is measured in nanoseconds so that two edits within a second are distinct.
    pub fn upsert_scanned_file(
        &self,
        rel_path: &str,
        size_bytes: i64,
        mtime_unix: i64,
    ) -> Result<i64> {
        if !valid_relative(rel_path) {
            return Err(DbError::Invalid("Expected a relative video path"));
        }
        let (dir, file) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
        let title = file.rsplit_once('.').map_or(file, |(name, _)| name);
        self.conn
            .prepare_cached("UPDATE videos SET listed=1 WHERE rel_path=?1 AND listed=0")?
            .execute(params![rel_path])?;
        let id=self.conn.prepare_cached(
            "INSERT INTO videos(rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,status,added_at)
             VALUES(?1,?2,?3,?4,?5,?6,'pending',unixepoch())
             ON CONFLICT(rel_path) DO UPDATE SET size_bytes=excluded.size_bytes,
                mtime_unix=excluded.mtime_unix,status='pending',thumb_path=NULL,duration_ms=NULL,error_msg=NULL
             WHERE videos.size_bytes<>excluded.size_bytes OR videos.mtime_unix<>excluded.mtime_unix
             RETURNING id")?.query_row(params![rel_path,dir,title,title.to_lowercase(),size_bytes,mtime_unix],|r|r.get(0)).optional()?;
        match id {
            Some(id) => Ok(id),
            None => Ok(self
                .conn
                .prepare_cached("SELECT id FROM videos WHERE rel_path=?1")?
                .query_row(params![rel_path], |r| r.get(0))?),
        }
    }

    pub fn query_feed(&self, filter: &FeedQuery) -> Result<Vec<VideoCard>> {
        macro_rules! feed {
            ($scope:ident, $order:literal) => {
                concat!(
                    card_sql!(),
                    filters!($scope),
                    " ORDER BY ",
                    $order,
                    " LIMIT ?3 OFFSET ?4"
                )
            };
        }
        let mut stmt = self
            .conn
            .prepare_cached(match (filter.continuing, filter.sort) {
                (true, Sort::Added) => feed!(history, "p.updated_at DESC,v.id DESC"),
                (true, Sort::Title) => feed!(history, "v.title_fold,v.id"),
                (_, Sort::Added) => feed!(feed, "v.added_at DESC,v.id DESC"),
                (_, Sort::Title) => feed!(feed, "v.title_fold,v.id"),
            })?;
        let rows = stmt.query_map(
            params![
                filter.rel_dir,
                pattern(&filter.search),
                filter.limit.min(100),
                filter.offset
            ],
            read_card,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn count_feed(&self, filter: &FeedQuery) -> Result<u32> {
        Ok(self
            .conn
            .prepare_cached(if filter.continuing {
                concat!(
                    "SELECT count(*) FROM playback_progress p JOIN videos v ON v.id=p.video_id",
                    filters!(history)
                )
            } else {
                concat!("SELECT count(*) FROM videos v", filters!(feed))
            })?
            .query_row(params![filter.rel_dir, pattern(&filter.search)], |r| {
                r.get(0)
            })?)
    }

    pub fn video_card(&self, id: i64) -> Result<Option<VideoCard>> {
        Ok(self
            .conn
            .prepare_cached(concat!(
                card_sql!(),
                " WHERE v.id=?1 AND (v.listed=1 OR p.position_ms>0)"
            ))?
            .query_row(params![id], read_card)
            .optional()?)
    }

    /// The prefix includes its closing separator. A directory name is never a LIKE pattern.
    pub fn child_folders(&self, parent: &str, search: &str) -> Result<Vec<Folder>> {
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}/")
        };
        let mut q = self.conn.prepare_cached(
            "WITH paths(tail) AS (
                SELECT substr(rel_dir,length(?1)+1) FROM videos
                WHERE listed=1 AND substr(rel_dir,1,length(?1))=?1
                  AND (?2 IS NULL OR title_fold LIKE ?2 ESCAPE '\\')
             ) SELECT substr(tail,1,instr(tail||'/','/')-1) AS child,count(*)
               FROM paths WHERE tail<>'' GROUP BY child",
        )?;
        let mut folders = q
            .query_map(params![prefix, pattern(search)], |r| {
                Ok(Folder {
                    name: r.get(0)?,
                    count: r.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        folders.sort_by_cached_key(|f| f.name.to_lowercase());
        Ok(folders)
    }
}

#[derive(Clone, Debug)]
pub struct Folder {
    pub name: String,
    pub count: u32,
}

fn pattern(search: &str) -> Option<String> {
    (!search.is_empty()).then(|| {
        let s = search
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        format!("%{s}%")
    })
}

fn read_card(r: &rusqlite::Row<'_>) -> rusqlite::Result<VideoCard> {
    Ok(VideoCard {
        id: r.get(0)?,
        rel_path: r.get(1)?,
        rel_dir: r.get(2)?,
        title: r.get(3)?,
        duration_ms: r.get(4)?,
        thumb_path: r.get(5)?,
        status: r.get(6)?,
        error_msg: r.get(7)?,
        added_at: r.get(8)?,
        position_ms: r.get(9)?,
    })
}
