use super::{Connection, Db, DbError, OptionalExtension, Result, params};
use crate::locale::tr;

pub struct VideoNote {
    pub id: i64,
    pub position_ms: i64,
    pub body: String,
    pub thumbnail: Option<Vec<u8>>,
}

pub enum NoteImage<'a> {
    Keep,
    Remove,
    Replace { data: &'a [u8], thumbnail: &'a [u8] },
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
    // Keep originals out of list queries and existing notes intact.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS note_images (
            note_id INTEGER PRIMARY KEY REFERENCES video_notes(id) ON DELETE CASCADE,
            thumbnail BLOB NOT NULL CHECK(length(thumbnail) BETWEEN 1 AND 100000),
            data BLOB NOT NULL CHECK(length(data) BETWEEN 1 AND 16777216))",
        [],
    )?;
    Ok(())
}

fn missing() -> DbError {
    DbError::Invalid(tr("Заметка не найдена", "Note not found"))
}

fn checked(body: &str, with_image: bool) -> Result<&str> {
    let body = body.trim();
    if body.is_empty() && with_image {
        // The original schema requires at least one character. Whitespace was
        // never accepted as a text note, so reserve one space for an image alone.
        return Ok(" ");
    }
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
            "SELECT id,position_ms,trim(body),thumbnail FROM video_notes
             LEFT JOIN note_images ON note_id=id WHERE video_id=?1 ORDER BY position_ms,id",
        )?;
        let rows = query.query_map(params![video], |row| {
            Ok(VideoNote {
                id: row.get(0)?,
                position_ms: row.get(1)?,
                body: row.get(2)?,
                thumbnail: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn note_image(&self, video: i64, id: i64) -> Result<Vec<u8>> {
        self.conn
            .query_row(
                "SELECT data FROM note_images JOIN video_notes ON note_id=id
             WHERE video_id=?1 AND id=?2",
                params![video, id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(missing)
    }

    pub fn note_time(&self, video: i64, id: i64) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT position_ms FROM video_notes WHERE video_id=?1 AND id=?2",
                params![video, id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(missing)
    }

    pub fn save_note(
        &self,
        video: i64,
        id: Option<i64>,
        position_ms: i64,
        body: &str,
        image: NoteImage<'_>,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let has_image = match image {
            NoteImage::Keep if id.is_some() && body.trim().is_empty() => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM note_images WHERE note_id=?1)",
                [id],
                |r| r.get(0),
            )?,
            NoteImage::Replace { .. } => true,
            _ => false,
        };
        let text = checked(body, has_image)?;
        let key = if let Some(id) = id {
            if tx.execute(
                "UPDATE video_notes SET body=?1,position_ms=?2 WHERE video_id=?3 AND id=?4",
                params![text, position_ms, video, id],
            )? != 1
            {
                return Err(missing());
            }
            id
        } else {
            tx.execute(
                "INSERT INTO video_notes(video_id,position_ms,body) VALUES(?1,?2,?3)",
                params![video, position_ms, text],
            )?;
            tx.last_insert_rowid()
        };
        match image {
            NoteImage::Keep => {}
            NoteImage::Remove => {
                tx.execute("DELETE FROM note_images WHERE note_id=?1", [key])?;
            }
            NoteImage::Replace { data, thumbnail } => {
                tx.execute(
                    "INSERT INTO note_images(note_id,thumbnail,data) VALUES(?1,?2,?3)
                     ON CONFLICT(note_id) DO UPDATE SET thumbnail=excluded.thumbnail,data=excluded.data",
                    params![key,thumbnail,data],
                )?;
            }
        }
        tx.commit()?;
        Ok(key)
    }

    pub fn add_note(&self, video: i64, position_ms: i64, body: &str) -> Result<i64> {
        self.save_note(video, None, position_ms, body, NoteImage::Keep)
    }

    pub fn edit_note(&self, video: i64, id: i64, body: &str) -> Result<()> {
        self.save_note(
            video,
            Some(id),
            self.note_time(video, id)?,
            body,
            NoteImage::Keep,
        )?;
        Ok(())
    }

    pub fn delete_note(&self, video: i64, id: i64) -> Result<()> {
        if self.conn.execute(
            "DELETE FROM video_notes WHERE video_id=?1 AND id=?2",
            params![video, id],
        )? != 1
        {
            return Err(missing());
        }
        Ok(())
    }
}
