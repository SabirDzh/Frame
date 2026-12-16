use super::{Db, DbError, Result, valid_relative};
use rusqlite::{OptionalExtension, params};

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
    pub limit: u32,
    pub offset: u32,
}
impl Default for FeedQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            rel_dir: None,
            sort: Sort::Added,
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

impl Db {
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
        // Only fixed statements are selected. Values from the UI are always bound.
        macro_rules! feed { ($order:literal)=>{concat!(
            "SELECT v.id,v.rel_path,v.rel_dir,v.title,v.duration_ms,v.thumb_path,v.status,v.error_msg,
                    v.added_at,p.position_ms FROM videos v
             LEFT JOIN playback_progress p ON p.video_id=v.id
             WHERE (?1 IS NULL OR v.rel_dir=?1)
               AND (?2 IS NULL OR v.title_fold LIKE ?2 ESCAPE '\\')
             ORDER BY ",$order," LIMIT ?3 OFFSET ?4")};}
        let mut stmt = self.conn.prepare_cached(match filter.sort {
            Sort::Added => feed!("v.added_at DESC,v.id DESC"),
            Sort::Title => feed!("v.title_fold,v.id"),
        })?;
        let pattern = (!filter.search.is_empty()).then(|| {
            let s = filter
                .search
                .to_lowercase()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{s}%")
        });
        let rows = stmt.query_map(
            params![
                filter.rel_dir,
                pattern,
                filter.limit.min(100),
                filter.offset
            ],
            |r| {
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
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
