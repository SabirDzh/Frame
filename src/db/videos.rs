use super::{Db, DbError, Result, valid_relative};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
macro_rules! card_sql {
    (columns) => {
        "SELECT v.id,v.rel_path,v.rel_dir,v.title,v.duration_ms,v.thumb_path,v.status,v.error_msg,
                v.added_at,v.size_bytes,v.mtime_unix,"
    };
    (feed) => {
        // Only look up progress for returned rows, not for rows skipped by OFFSET.
        concat!(
            card_sql!(columns),
            "(SELECT position_ms FROM playback_progress p WHERE p.video_id=v.id) FROM videos v"
        )
    };
    (history) => {
        // Keep the small history table on the outside of the join, even when
        // sorting by title would tempt SQLite to walk the entire library.
        concat!(
            card_sql!(columns),
            "p.position_ms FROM playback_progress p CROSS JOIN videos v ON v.id=p.video_id"
        )
    };
}

// An exclusion affects automatic discovery, never the explicit watch history.
// Starting playback still revalidates the file against the connected root.
macro_rules! filters {
    (feed) => {
        concat!(" WHERE v.listed=1", filters!(search))
    };
    (sparse) => {
        concat!(
            " WHERE v.id IN (SELECT v.id FROM videos v",
            filters!(feed),
            ")"
        )
    };
    (folder) => {
        concat!(filters!(feed), " AND v.rel_dir=?1")
    };
    (history) => {
        concat!(
            " WHERE p.position_ms>0 AND (v.listed=1 OR v.id NOT IN (SELECT video_id FROM recycled)) AND (?1 IS NULL OR v.rel_dir=?1)
        AND (coalesce(v.duration_ms,0)=0 OR p.position_ms<v.duration_ms)",
            filters!(search)
        )
    };
    (search) => {
        // Bind ?1 (the directory) on all paths. The global feed skips this
        // slot so folder queries have a direct indexable equality.
        " AND (?2 IS NULL OR v.title_fold LIKE ?2 ESCAPE '\\')"
    };
}

#[derive(Debug, Clone, Copy, Default)]
pub enum Sort {
    #[default]
    Added,
    Title,
    Shortest,
    Longest,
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
    pub size_bytes: i64,
    pub mtime_unix: i64,
    pub position_ms: Option<i64>,
}

// SQLite's BINARY order is lexical. Prefix digit runs with the size of
// their significant part, so even numbers larger than u64 sort naturally.
// Keep this separate from title_fold: searches must still find "002".
fn title_key(folded: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(folded.len());
    let mut rest = folded;
    while let Some(i) = rest.find(|c: char| c.is_ascii_digit()) {
        let (prefix, digits) = rest.split_at(i);
        out.push_str(prefix);
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        let value = digits[..end].trim_start_matches('0');
        write!(out, "0{:08x}{value}", value.len()).unwrap();
        rest = &digits[end..];
    }
    out.push_str(rest);
    out.replace('ё', "е")
}

// Additive migration. Older Frame versions can still write rows, which
// will have a NULL key until this library is reopened by a newer client.
pub(super) fn prepare_sorting(conn: &rusqlite::Connection) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        params!["videos", "title_key"],
        |r| r.get::<_, bool>(0),
    )? {
        tx.execute("ALTER TABLE videos ADD COLUMN title_key TEXT", params![])?;
    }
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_missing_key ON videos(id) WHERE title_key IS NULL",
        params![],
    )?;
    {
        let mut read =
            tx.prepare("SELECT id,title_fold FROM videos WHERE title_key IS NULL LIMIT 256")?;
        let mut write = tx.prepare("UPDATE videos SET title_key=?1 WHERE id=?2")?;
        loop {
            let rows = read
                .query_map(params![], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.is_empty() {
                break;
            }
            for (id, folded) in rows {
                write.execute(params![title_key(&folded), id])?;
            }
        }
    }
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_natural_title ON videos(title_key,id) WHERE listed=1",
        params![],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_natural_dir ON videos(rel_dir,title_key,id) WHERE listed=1",
        params![],
    )?;
    // Both directions use the same index. Zero means the decoder could
    // not determine a duration, so group it with pending/failed videos.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_listed_duration ON videos(NULLIF(duration_ms,0),id) WHERE listed=1",
        params![],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS idx_listed_dir_duration ON videos(rel_dir,NULLIF(duration_ms,0),id) WHERE listed=1",
        params![],
    )?;
    tx.commit()?;
    Ok(())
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
        let folded = title.to_lowercase();
        self.0
            .conn
            .prepare_cached("INSERT INTO temp.scan_files VALUES(?1,?2,?3,?4,?5,?6,?7)")?
            .execute(params![
                path,
                dir,
                title,
                folded,
                size,
                mtime,
                title_key(&folded)
            ])?;
        Ok(())
    }

    pub(crate) fn publish(self) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.0.conn, TransactionBehavior::Immediate)?;
        // Keep IDs, history and cached results for absent or excluded files.
        // A returning path with the same fingerprint needs no decoding.
        let removed = tx.execute(
            "UPDATE videos SET listed=0 WHERE listed=1 AND rel_path NOT IN (SELECT rel_path FROM temp.scan_files)",
            params![],
        )?;
        let restored = tx.execute(
            "UPDATE videos SET listed=1 WHERE listed=0 AND rel_path IN (SELECT rel_path FROM temp.scan_files)",
            params![],
        )?;
        let updated = tx.execute(
            "INSERT INTO videos(rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,status,added_at,title_key)
             SELECT rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,'pending',unixepoch(),title_key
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
        if restored > 0 {
            tx.execute("DELETE FROM recycled WHERE EXISTS (SELECT 1 FROM videos v WHERE v.id=recycled.video_id AND v.listed=1)",params![])?;
        }
        tx.commit()?;
        Ok(removed + restored + updated > 0)
    }
}

impl Db {
    pub(crate) fn begin_scan(&self) -> Result<ScanBatch<'_>> {
        self.conn.execute(
            "CREATE TEMP TABLE scan_files(
                rel_path TEXT NOT NULL UNIQUE, rel_dir TEXT, title TEXT, title_fold TEXT,
                size_bytes INTEGER, mtime_unix INTEGER,title_key TEXT)",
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
        let folded = title.to_lowercase();
        let id=self.conn.prepare_cached(
            "INSERT INTO videos(rel_path,rel_dir,title,title_fold,size_bytes,mtime_unix,status,added_at,title_key)
             VALUES(?1,?2,?3,?4,?5,?6,'pending',unixepoch(),?7)
             ON CONFLICT(rel_path) DO UPDATE SET size_bytes=excluded.size_bytes,
                mtime_unix=excluded.mtime_unix,status='pending',thumb_path=NULL,duration_ms=NULL,error_msg=NULL
             WHERE videos.size_bytes<>excluded.size_bytes OR videos.mtime_unix<>excluded.mtime_unix
             RETURNING id")?.query_row(params![rel_path,dir,title,folded,size_bytes,mtime_unix,title_key(&folded)],|r|r.get(0)).optional()?;
        match id {
            Some(id) => Ok(id),
            None => Ok(self
                .conn
                .prepare_cached("SELECT id FROM videos WHERE rel_path=?1")?
                .query_row(params![rel_path], |r| r.get(0))?),
        }
    }

    pub fn query_feed(&self, filter: &FeedQuery) -> Result<Vec<VideoCard>> {
        self.query_feed_page(filter, u32::MAX)
    }

    /// The count is only a query plan hint. It may be stale and never
    /// constrains which rows can appear or how many are returned.
    pub fn query_feed_page(&self, filter: &FeedQuery, total: u32) -> Result<Vec<VideoCard>> {
        macro_rules! feed {
            ($source:ident, $scope:ident, $order:literal) => {
                concat!(
                    card_sql!($source),
                    filters!($scope),
                    " ORDER BY ",
                    $order,
                    " LIMIT ?3 OFFSET ?4"
                )
            };
        }
        macro_rules! ordered {
            ($source:ident, $scope:ident, $date:literal) => {
                match filter.sort {
                    Sort::Added => feed!($source, $scope, $date),
                    Sort::Title => feed!($source, $scope, "v.title_key,v.id"),
                    Sort::Shortest => feed!(
                        $source,
                        $scope,
                        "NULLIF(v.duration_ms,0) ASC NULLS LAST,v.id"
                    ),
                    Sort::Longest => feed!(
                        $source,
                        $scope,
                        "NULLIF(v.duration_ms,0) DESC NULLS LAST,v.id DESC"
                    ),
                }
            };
        }
        let sql = if filter.continuing {
            ordered!(history, history, "p.updated_at DESC,p.video_id DESC")
        } else if filter.rel_dir.is_some() {
            ordered!(feed, folder, "v.added_at DESC,v.id DESC")
        } else if !filter.search.is_empty() && total < filter.limit.min(100) {
            // Sort just the matches for sparse searches.
            ordered!(feed, sparse, "v.added_at DESC,v.id DESC")
        } else {
            ordered!(feed, feed, "v.added_at DESC,v.id DESC")
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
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

    /// A duration can move a row across page boundaries. Read the cached
    /// pages under one snapshot even if another thumbnail finishes meanwhile.
    pub fn reordered_pages(
        &self,
        filter: &FeedQuery,
        total: u32,
        starts: &[usize],
    ) -> Result<Vec<(usize, Vec<VideoCard>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut query = filter.clone();
        let mut pages = Vec::with_capacity(starts.len());
        for &start in starts {
            query.offset =
                u32::try_from(start).map_err(|_| DbError::Invalid("Invalid page offset"))?;
            pages.push((start, self.query_feed_page(&query, total)?));
        }
        tx.commit()?;
        Ok(pages)
    }

    /// Keep both sides of a folder view on the same committed snapshot.
    pub fn catalog_summary(&self, filter: &FeedQuery) -> Result<(u32, Vec<Folder>)> {
        let tx = self.conn.unchecked_transaction()?;
        let count = self.count_feed(filter)?;
        let folders = match &filter.rel_dir {
            Some(dir) => self.child_folders(dir, &filter.search)?,
            None => Vec::new(),
        };
        tx.commit()?;
        Ok((count, folders))
    }

    pub fn count_feed(&self, filter: &FeedQuery) -> Result<u32> {
        Ok(self
            .conn
            .prepare_cached(if filter.continuing {
                // No ordering needed here. Scan by video_id so both tables
                // are traversed in the same order, avoiding random lookups.
                concat!(
                    "SELECT count(*) FROM playback_progress p NOT INDEXED CROSS JOIN videos v ON v.id=p.video_id",
                    filters!(history)
                )
            } else if filter.rel_dir.is_some() {
                concat!("SELECT count(*) FROM videos v", filters!(folder))
            } else {
                concat!("SELECT count(*) FROM videos v", filters!(feed))
            })?
            .query_row(params![filter.rel_dir, pattern(&filter.search)], |r| {
                r.get(0)
            })?)
    }

    // Match neighbor() exactly. The folder and position come from the
    // current row, independent of filters or sorting in the library.
    pub fn preceding_count(&self, id: i64) -> Result<u32> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM videos a JOIN videos v ON v.rel_dir=a.rel_dir
             WHERE a.id=?1 AND a.listed=1 AND v.listed=1 AND (v.title_key,v.id)<(a.title_key,a.id)",
            )?
            .query_row(params![id], |r| r.get(0))?)
    }

    pub fn following_count(&self, id: i64) -> Result<u32> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM videos a JOIN videos v ON v.rel_dir=a.rel_dir
             WHERE a.id=?1 AND a.listed=1 AND v.listed=1 AND (v.title_key,v.id)>(a.title_key,a.id)",
            )?
            .query_row(params![id], |r| r.get(0))?)
    }

    pub fn following_page(&self, id: i64, offset: usize, limit: usize) -> Result<Vec<VideoCard>> {
        let mut query = self.conn.prepare_cached(concat!(
            card_sql!(feed),
            " JOIN videos a ON a.rel_dir=v.rel_dir
              WHERE a.id=?1 AND a.listed=1 AND v.listed=1 AND (v.title_key,v.id)>(a.title_key,a.id)
              ORDER BY v.title_key,v.id LIMIT ?2 OFFSET ?3"
        ))?;
        let rows = query.query_map(params![id, limit.min(100) as i64, offset as i64], read_card)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn video_card(&self, id: i64) -> Result<Option<VideoCard>> {
        Ok(self
            .conn
            .prepare_cached(concat!(
                card_sql!(columns),
                "p.position_ms FROM videos v LEFT JOIN playback_progress p ON p.video_id=v.id",
                " WHERE v.id=?1 AND (v.listed=1 OR (p.position_ms>0 AND v.id NOT IN (SELECT video_id FROM recycled)))"
            ))?
            .query_row(params![id], read_card)
            .optional()?)
    }

    /// The prefix includes its closing separator. A directory name is never a LIKE pattern.
    pub fn child_folders(&self, parent: &str, search: &str) -> Result<Vec<Folder>> {
        // In SQLite's BINARY order the successor of '/' is '0'. The range
        // excludes the parent itself and similarly named siblings, even when
        // the name contains literal '%', '_' or non-ASCII characters.
        // The listed-folder index is ordered by the complete path. Count
        // matches in that order first, so substring extraction and the final
        // grouping touch one row per directory instead of one per video.
        macro_rules! children {
            ($range:literal) => {
                concat!(
                    "WITH paths(tail,n) AS (
                    SELECT substr(rel_dir,length(?1)+1),count(*) FROM videos
                    WHERE listed=1 AND rel_dir>?1 ",
                    $range,
                    " AND (?2 IS NULL OR title_fold LIKE ?2 ESCAPE '\\')
                    GROUP BY rel_dir
                    UNION ALL SELECT substr(rel_dir,length(?1)+1),0 FROM created_folders
                    WHERE ?2 IS NULL AND rel_dir>?1 ",
                    $range,
                    "
                 ) SELECT substr(tail,1,instr(tail||'/','/')-1) AS child,sum(n)
                   FROM paths GROUP BY child"
                )
            };
        }
        let mut q = self.conn.prepare_cached(if parent.is_empty() {
            children!("")
        } else {
            children!("AND rel_dir<?3")
        })?;
        let mut rows = if parent.is_empty() {
            q.query(params!["", pattern(search)])?
        } else {
            q.query(params![
                format!("{parent}/"),
                pattern(search),
                format!("{parent}0")
            ])?
        };
        let mut folders = Vec::new();
        while let Some(row) = rows.next()? {
            folders.push(Folder {
                name: row.get(0)?,
                count: row.get(1)?,
            });
        }
        folders.sort_by_cached_key(|f| title_key(&f.name.to_lowercase()));
        Ok(folders)
    }
}

#[derive(Clone, Debug)]
pub struct Folder {
    pub name: String,
    pub count: u32,
}

/// Snapshot of the player's queue position, independent of the catalog filter.
pub struct QueuePage {
    pub id: i64,
    pub index: usize,
    pub has_next: bool,
    pub dir: String,
    pub start: usize,
    pub limit: usize,
}

impl QueuePage {
    pub fn read(&self, db: &Db) -> Result<Vec<VideoCard>> {
        // A video opened from history may no longer be listed.
        if self.start == 0 && self.index == 0 && !self.has_next {
            return Ok(db.video_card(self.id)?.into_iter().collect());
        }
        if self.start > self.index {
            return db.following_page(self.id, self.start - self.index - 1, self.limit);
        }
        db.query_feed(&FeedQuery {
            rel_dir: Some(self.dir.clone()),
            sort: Sort::Title,
            offset: self.start as u32,
            limit: self.limit as u32,
            ..Default::default()
        })
    }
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
        size_bytes: r.get(9)?,
        mtime_unix: r.get(10)?,
        position_ms: r.get(11)?,
    })
}

impl VideoCard {
    pub fn file_token(&self) -> String {
        format!("{}:{}:{}", self.id, self.size_bytes, self.mtime_unix)
    }
}

impl Db {
    pub(crate) fn created_folders(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT rel_dir FROM created_folders")?;
        Ok(stmt
            .query_map(params![], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn forget_folder(&self, dir: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM created_folders WHERE rel_dir=?1", params![dir])?;
        Ok(())
    }

    pub(crate) fn record_folder(
        &self,
        dir: &str,
        create: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use std::io::Error;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(Error::other)?;
        tx.execute(
            "INSERT OR IGNORE INTO created_folders(rel_dir) VALUES(?1)",
            params![dir],
        )
        .map_err(Error::other)?;
        create()?;
        tx.commit().map_err(Error::other)
    }

    /// Reserve the whole subtree before the OS call. A failed operation
    /// drops the transaction, including any changes to empty folders.
    pub(crate) fn relocate_folder(
        &self,
        source: &str,
        target: Option<&str>,
        apply: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(Error::other)?;
        // Same binary prefix range as child_folders, including the folder itself.
        macro_rules! subtree {
            ($sql:literal) => {
                concat!(
                    $sql,
                    " WHERE (rel_dir=?1 OR (rel_dir>(?1||'/') AND rel_dir<(?1||'0')))"
                )
            };
        }
        if let Some(target) = target {
            let reserve = |err: rusqlite::Error| {
                if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
                    Error::from(ErrorKind::AlreadyExists)
                } else {
                    Error::other(err)
                }
            };
            tx.execute(
                concat!(
                    subtree!(
                        "UPDATE videos SET rel_path=?2||substr(rel_path,length(?1)+1),
                    rel_dir=?2||substr(rel_dir,length(?1)+1)"
                    ),
                    " AND id NOT IN (SELECT video_id FROM recycled)"
                ),
                params![source, target],
            )
            .map_err(reserve)?;
            tx.execute(
                subtree!("UPDATE created_folders SET rel_dir=?2||substr(rel_dir,length(?1)+1)"),
                params![source, target],
            )
            .map_err(reserve)?;
        } else {
            tx.execute(
                subtree!("INSERT OR IGNORE INTO recycled(video_id) SELECT id FROM videos"),
                params![source],
            )
            .map_err(Error::other)?;
            tx.execute(subtree!("UPDATE videos SET listed=0"), params![source])
                .map_err(Error::other)?;
            tx.execute(subtree!("DELETE FROM created_folders"), params![source])
                .map_err(Error::other)?;
        }
        // Retain an emptied parent and moved folders even without indexed videos.
        for dir in [source.rsplit_once('/').map(|(dir, _)| dir), target]
            .into_iter()
            .flatten()
        {
            tx.execute(
                "INSERT OR IGNORE INTO created_folders(rel_dir) VALUES(?1)",
                params![dir],
            )
            .map_err(Error::other)?;
        }
        apply()?;
        tx.commit().map_err(Error::other)
    }

    /// Check the card snapshot and reserve the destination before touching
    /// disk. The id, watch history, notes and thumbnail belong to the video.
    pub(crate) fn relocate(
        &self,
        card: &VideoCard,
        target: Option<&str>,
        apply: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .map_err(Error::other)?;
        let changed = if let Some(path) = target {
            let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
            let (title, _) = file.rsplit_once('.').ok_or(ErrorKind::InvalidInput)?;
            let folded = title.to_lowercase();
            // Never overwrite another video's metadata, even if its disk is absent.
            let conflict: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM videos WHERE rel_path=?1 AND id<>?2)",
                    params![path, card.id],
                    |r| r.get(0),
                )
                .map_err(Error::other)?;
            if conflict {
                return Err(ErrorKind::AlreadyExists.into());
            }
            tx.execute(
                "UPDATE videos SET rel_path=?1,rel_dir=?2,title=?3,title_fold=?4,title_key=?5
                WHERE id=?6 AND rel_path=?7 AND size_bytes=?8 AND mtime_unix=?9 AND listed=1",
                params![
                    path,
                    dir,
                    title,
                    folded,
                    title_key(&folded),
                    card.id,
                    card.rel_path,
                    card.size_bytes,
                    card.mtime_unix
                ],
            )
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO recycled(video_id) VALUES(?1)",
                params![card.id],
            )
            .map_err(Error::other)?;
            tx.execute(
                "UPDATE videos SET listed=0
                WHERE id=?1 AND rel_path=?2 AND size_bytes=?3 AND mtime_unix=?4 AND listed=1",
                params![card.id, card.rel_path, card.size_bytes, card.mtime_unix],
            )
        }
        .map_err(Error::other)?;
        if changed != 1 {
            return Err(ErrorKind::NotFound.into());
        }
        apply()?;
        tx.commit().map_err(Error::other)
    }
}
