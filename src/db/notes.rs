use super::{Connection, Db, DbError, Result, params};
use crate::locale::tr;

pub struct VideoNote {
    pub id: i64,
    pub position_ms: i64,
    pub body: String,
}

pub(super) fn prepare(conn: &Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS video_notes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            video_id INTEGER NOT NULL REFERENCES videos(id) ON DELETE CASCADE,
            position_ms INTEGER NOT NULL CHECK(position_ms >= 0),
            body TEXT NOT NULL CHECK(length(body) BETWEEN 1 AND 4096))",
        params![],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_video_notes_time ON video_notes(video_id,position_ms,id)",
        params![],
    )?;
    Ok(())
}

fn checked(body: &str) -> Result<&str> {
    let body = body.trim();
    if body.is_empty() || body.contains('\0') || body.chars().count() > 4096 {
        return Err(DbError::Invalid(tr(
            "Введите от 1 до 4096 символов",
            "Enter 1 to 4096 characters",
        )));
    }
    Ok(body)
}

impl Db {
    pub fn notes(&self, video: i64) -> Result<Vec<VideoNote>> {
        let mut query = self.conn.prepare(
            "SELECT id,position_ms,body FROM video_notes WHERE video_id=?1 ORDER BY position_ms,id",
        )?;
        let rows = query.query_map(params![video], |row| {
            Ok(VideoNote {
                id: row.get(0)?,
                position_ms: row.get(1)?,
                body: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_note(&self, video: i64, position_ms: i64, body: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO video_notes(video_id,position_ms,body) VALUES(?1,?2,?3)",
            params![video, position_ms, checked(body)?],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn edit_note(&self, video: i64, id: i64, body: &str) -> Result<()> {
        if self.conn.execute(
            "UPDATE video_notes SET body=?1 WHERE video_id=?2 AND id=?3",
            params![checked(body)?, video, id],
        )? != 1
        {
            return Err(DbError::Invalid(tr("Заметка не найдена", "Note not found")));
        }
        Ok(())
    }

    pub fn delete_note(&self, video: i64, id: i64) -> Result<()> {
        if self.conn.execute(
            "DELETE FROM video_notes WHERE video_id=?1 AND id=?2",
            params![video, id],
        )? != 1
        {
            return Err(DbError::Invalid(tr("Заметка не найдена", "Note not found")));
        }
        Ok(())
    }
}
