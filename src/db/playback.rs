use super::{Db, Result};
use rusqlite::{OptionalExtension, params};

impl Db {
    pub fn save_position(&self, video_id: i64, position_ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO playback_progress(video_id,position_ms,updated_at) VALUES(?1,?2,unixepoch())
             ON CONFLICT(video_id) DO UPDATE SET position_ms=excluded.position_ms,updated_at=excluded.updated_at",
            params![video_id,position_ms])?;
        Ok(())
    }
    pub fn position(&self, video_id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT position_ms FROM playback_progress WHERE video_id=?1",
                params![video_id],
                |r| r.get(0),
            )
            .optional()?)
    }
}
