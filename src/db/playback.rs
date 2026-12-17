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

impl Db {
    pub fn clear_position(&self, video_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM playback_progress WHERE video_id=?1",
            params![video_id],
        )?;
        Ok(())
    }

    /// The order is identical to Sort::Title, including the tie-break for
    /// duplicate titles and two files that only differ by their extension.
    pub fn next_video_in_folder(&self, video_id: i64) -> Result<Option<i64>> {
        self.neighbor(video_id, false)
    }
    pub fn previous_video_in_folder(&self, video_id: i64) -> Result<Option<i64>> {
        self.neighbor(video_id, true)
    }
    fn neighbor(&self, video_id: i64, previous: bool) -> Result<Option<i64>> {
        let sql = if previous {
            "SELECT n.id FROM videos v JOIN videos n ON n.rel_dir=v.rel_dir
             WHERE v.id=?1 AND v.listed=1 AND n.listed=1 AND (n.title_key,n.id)<(v.title_key,v.id)
             ORDER BY n.title_key DESC,n.id DESC LIMIT 1"
        } else {
            "SELECT n.id FROM videos v JOIN videos n ON n.rel_dir=v.rel_dir
             WHERE v.id=?1 AND v.listed=1 AND n.listed=1 AND (n.title_key,n.id)>(v.title_key,v.id)
             ORDER BY n.title_key,n.id LIMIT 1"
        };
        Ok(self
            .conn
            .prepare_cached(sql)?
            .query_row(params![video_id], |row| row.get(0))
            .optional()?)
    }
}
