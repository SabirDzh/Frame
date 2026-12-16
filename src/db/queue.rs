use super::{Db, DbError, Result, valid_relative};
use rusqlite::{OptionalExtension, params};

#[derive(Debug, Clone)]
pub struct IndexJob {
    pub video_id: i64,
    pub rel_path: String,
    pub size_bytes: i64,
    pub mtime_unix: i64,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueCounts {
    pub pending: i64,
    pub done: i64,
    pub failed: i64,
}

impl Db {
    // A single worker owns the queue. An interrupted job stays pending until its result commits.
    pub fn next_pending_job(&self) -> Result<Option<IndexJob>> {
        Ok(self.conn.prepare_cached(
            "SELECT id,rel_path,size_bytes,mtime_unix FROM videos WHERE status='pending' ORDER BY id LIMIT 1")?
            .query_row(params![],|r|Ok(IndexJob{video_id:r.get(0)?,rel_path:r.get(1)?,size_bytes:r.get(2)?,mtime_unix:r.get(3)?})).optional()?)
    }

    pub fn finish_job(&self, job: &IndexJob, duration_ms: i64, thumb_path: &str) -> Result<bool> {
        if duration_ms < 0 || !valid_relative(thumb_path) || thumb_path.contains(['/', '\\', ':']) {
            return Err(DbError::Invalid("Invalid preview result"));
        }
        Ok(self.conn.execute(
            "UPDATE videos SET status='done',duration_ms=?1,thumb_path=?2,error_msg=NULL
             WHERE id=?3 AND size_bytes=?4 AND mtime_unix=?5 AND status='pending'",
            params![
                duration_ms,
                thumb_path,
                job.video_id,
                job.size_bytes,
                job.mtime_unix
            ],
        )? == 1)
    }

    pub fn fail_job(&self, job: &IndexJob, error: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE videos SET status='failed',error_msg=?1,thumb_path=NULL,duration_ms=NULL
             WHERE id=?2 AND size_bytes=?3 AND mtime_unix=?4 AND status='pending'",
            params![error, job.video_id, job.size_bytes, job.mtime_unix],
        )? == 1)
    }

    pub fn queue_counts(&self) -> Result<QueueCounts> {
        Ok(self.conn.query_row(
            "SELECT count(*) FILTER(WHERE status='pending'),
          count(*) FILTER(WHERE status='done'),count(*) FILTER(WHERE status='failed') FROM videos",
            params![],
            |r| {
                Ok(QueueCounts {
                    pending: r.get(0)?,
                    done: r.get(1)?,
                    failed: r.get(2)?,
                })
            },
        )?)
    }

    pub fn user_paused(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT user_paused FROM indexer_state WHERE id=1",
            params![],
            |r| r.get(0),
        )?)
    }
    pub fn set_user_paused(&self, paused: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE indexer_state SET user_paused=?1 WHERE id=1 AND user_paused<>?1",
            params![paused],
        )?;
        Ok(())
    }
}
