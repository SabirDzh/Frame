use super::{Db, Result};
use rusqlite::{OptionalExtension, params};

/// Stored in the registry DB, shared by every library on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewSettings {
    pub autoplay: bool,
    pub history: bool,
}

impl Db {
    /// Keep a link across renames, but never offer it for a replaced file.
    pub fn remember_video_source(&self, id: i64, url: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO video_sources(video_id,size_bytes,mtime_unix,public_url)
             SELECT id,size_bytes,mtime_unix,?2 FROM videos WHERE id=?1",
            params![id, url],
        )?;
        Ok(())
    }

    pub fn video_source(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT s.public_url FROM video_sources s JOIN videos v ON s.video_id=v.id
             WHERE v.id=?1 AND s.size_bytes=v.size_bytes AND s.mtime_unix=v.mtime_unix",
                params![id],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn prepare_preview_settings(&self) -> Result<()> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS preview_settings(
                id INTEGER PRIMARY KEY CHECK(id=1),
                autoplay INTEGER NOT NULL CHECK(autoplay IN(0,1)),
                history INTEGER NOT NULL CHECK(history IN(0,1)))",
            params![],
        )?;
        Ok(())
    }

    pub fn preview_settings(&self) -> Result<PreviewSettings> {
        self.prepare_preview_settings()?;
        Ok(self
            .conn
            .query_row(
                "SELECT autoplay,history FROM preview_settings WHERE id=1",
                params![],
                |r| {
                    Ok(PreviewSettings {
                        autoplay: r.get(0)?,
                        history: r.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or(PreviewSettings {
                autoplay: true,
                history: true,
            }))
    }

    pub fn save_preview_settings(&self, settings: PreviewSettings) -> Result<()> {
        self.prepare_preview_settings()?;
        self.conn.execute(
            "INSERT INTO preview_settings(id,autoplay,history) VALUES(1,?1,?2)
             ON CONFLICT(id) DO UPDATE SET autoplay=excluded.autoplay,history=excluded.history",
            params![settings.autoplay, settings.history],
        )?;
        Ok(())
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_settings_persist_without_touching_existing_positions() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let id = db.upsert_scanned_file("film.mp4", 1, 0).unwrap();
        db.save_position(id, 17_000).unwrap();
        let mut settings = db.preview_settings().unwrap();
        assert!(settings.autoplay && settings.history);
        for (autoplay, history) in [(true, false), (false, true), (false, false), (true, true)] {
            settings.autoplay = autoplay;
            settings.history = history;
            db.save_preview_settings(settings).unwrap();
            assert_eq!(db.preview_settings().unwrap(), settings);
            assert_eq!(db.position(id).unwrap(), Some(17_000));
        }
    }
}

/// Shared across library slots. Zero follows the OS for both selectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplaySettings {
    pub language: i32,
    pub theme: i32,
    pub show_paths: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            language: 0,
            theme: 0,
            show_paths: true,
        }
    }
}

impl Db {
    fn prepare_display(&self) -> Result<()> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS display_settings(
                id INTEGER PRIMARY KEY CHECK(id=1),
                language INTEGER NOT NULL CHECK(language BETWEEN 0 AND 2),
                theme INTEGER NOT NULL CHECK(theme BETWEEN 0 AND 2),
                show_paths INTEGER NOT NULL CHECK(show_paths IN(0,1)))",
            params![],
        )?;
        Ok(())
    }

    pub fn display_settings(&self) -> Result<DisplaySettings> {
        self.prepare_display()?;
        Ok(self
            .conn
            .query_row(
                "SELECT language,theme,show_paths FROM display_settings WHERE id=1",
                params![],
                |r| {
                    Ok(DisplaySettings {
                        language: r.get(0)?,
                        theme: r.get(1)?,
                        show_paths: r.get(2)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn save_display_settings(&self, value: DisplaySettings) -> Result<()> {
        self.prepare_display()?;
        self.conn.execute(
            "INSERT INTO display_settings(id,language,theme,show_paths) VALUES(1,?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET language=excluded.language,theme=excluded.theme,show_paths=excluded.show_paths",
            params![value.language,value.theme,value.show_paths])?;
        Ok(())
    }
}

/// Player output preferences live in the registry, independent of the media.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoSettings {
    pub quality: i32,
    pub sharpen: bool,
}

impl Db {
    fn prepare_video_settings(&self) -> Result<()> {
        self.conn.execute(
            "CREATE TABLE IF NOT EXISTS video_settings(
                id INTEGER PRIMARY KEY CHECK(id=1),
                quality INTEGER NOT NULL CHECK(quality BETWEEN 0 AND 7),
                sharpen INTEGER NOT NULL CHECK(sharpen IN(0,1)))",
            [],
        )?;
        Ok(())
    }

    pub fn video_settings(&self) -> Result<VideoSettings> {
        self.prepare_video_settings()?;
        Ok(self
            .conn
            .query_row(
                "SELECT quality,sharpen FROM video_settings WHERE id=1",
                [],
                |r| {
                    Ok(VideoSettings {
                        quality: r.get(0)?,
                        sharpen: r.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn save_video_settings(&self, value: VideoSettings) -> Result<()> {
        self.prepare_video_settings()?;
        self.conn.execute(
            "INSERT INTO video_settings(id,quality,sharpen) VALUES(1,?1,?2)
             ON CONFLICT(id) DO UPDATE SET quality=excluded.quality,sharpen=excluded.sharpen",
            params![value.quality, value.sharpen],
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn quality_settings_persist_without_changing_display_preferences() {
    let dir = crate::common::Temp::new();
    let path = dir.path().join("settings.sqlite");
    let db = Db::open(&path).unwrap();
    assert_eq!(db.video_settings().unwrap(), VideoSettings::default());
    let value = VideoSettings {
        quality: 3,
        sharpen: true,
    };
    db.save_video_settings(value).unwrap();
    assert!(
        db.save_video_settings(VideoSettings {
            quality: 8,
            ..value
        })
        .is_err()
    );
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.video_settings().unwrap(), value);
    assert_eq!(db.display_settings().unwrap(), DisplaySettings::default());
}
