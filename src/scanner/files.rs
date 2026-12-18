//! The only file management entry points. The indexer and decoder remain read-only.
mod native;
use super::{db_error, exclusions, source_file};
use crate::{
    db::{Db, SavedLibraryRoot, VideoCard, valid_relative},
    volume::{self, VolumeStatus},
};
use std::{
    fs,
    io::{self, ErrorKind, Result},
    path::{Path, PathBuf},
};

fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.trim() != name
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        || name.encode_utf16().count() > 255
    {
        return false;
    }
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON" | "PRN" | "NUL" | "AUX" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|p| {
        base.strip_prefix(p).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

pub(super) fn directory(root: &Path, rel: &str, exclude: Option<&Path>) -> Result<PathBuf> {
    if !rel.is_empty() && !valid_relative(rel) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut path = root.to_path_buf();
    for part in rel.split('/').filter(|s| !s.is_empty()) {
        path.push(part);
        let meta = path.symlink_metadata()?;
        if !meta.is_dir()
            || volume::is_link(&meta)
            || exclusions::skip_dir(&path)
            || exclude.is_some_and(|p| path.starts_with(p))
            || path
                .join(".nomedia")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    let resolved = path.canonicalize()?;
    if !resolved.starts_with(root)
        || exclude.is_some_and(|p| resolved.starts_with(p))
        || !volume::same_library_volume(root, &resolved)?
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(resolved)
}

pub struct LibraryFiles<'a> {
    db: &'a Db,
    root: PathBuf,
    exclude: &'a Path,
}

impl<'a> LibraryFiles<'a> {
    pub fn open(db: &'a Db, saved: &SavedLibraryRoot, exclude: &'a Path) -> Result<Self> {
        let VolumeStatus::Available(root) = volume::resolve_root_path(saved) else {
            return Err(ErrorKind::NotFound.into());
        };
        if db.library_root().map_err(db_error)?.as_ref() != Some(saved) || root.starts_with(exclude)
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(Self { db, root, exclude })
    }

    fn folder(&self, dir: &str) -> Result<PathBuf> {
        directory(&self.root, dir, Some(self.exclude))
    }

    pub fn children(&self, dir: &str) -> Result<Vec<String>> {
        let path = self.folder(dir)?;
        let mut names = Vec::new();
        for entry in fs::read_dir(path)?.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let path = entry.path();
            if path.starts_with(self.exclude)
                || exclusions::skip_dir(&path)
                || !path
                    .symlink_metadata()
                    .is_ok_and(|m| !volume::is_link(&m) && m.is_dir())
            {
                continue;
            }
            names.push(name);
        }
        names.sort_by_cached_key(|n| n.to_lowercase());
        Ok(names)
    }

    pub fn create(&self, dir: &str, name: &str) -> Result<()> {
        if !valid_name(name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let target = self.folder(dir)?.join(name);
        if exclusions::skip_dir(&target) || target.starts_with(self.exclude) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.db.record_folder(&join(dir, name), || {
            let path = self.folder(dir)?.join(name);
            if path != target {
                return Err(ErrorKind::NotFound.into());
            }
            fs::create_dir(path)
        })
    }

    pub fn card(&self, relative: &str, token: &str) -> Result<VideoCard> {
        let id = token
            .split(':')
            .next()
            .and_then(|id| id.parse().ok())
            .ok_or(ErrorKind::InvalidInput)?;
        self.db
            .video_card(id)
            .map_err(db_error)?
            .filter(|v| v.rel_path == relative && v.file_token() == token)
            .ok_or_else(|| ErrorKind::NotFound.into())
    }

    fn source(&self, card: &VideoCard) -> Result<PathBuf> {
        let parent = self.folder(&card.rel_dir)?;
        let (path, stamp) = source_file(&self.root, &card.rel_path)?;
        if path.parent() != Some(&parent) || stamp != (card.size_bytes, card.mtime_unix) {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(path)
    }

    pub fn absolute(&self, card: &VideoCard) -> Result<String> {
        let path = self.source(card)?;
        let text = path.to_str().ok_or(ErrorKind::InvalidData)?;
        #[cfg(windows)]
        let text = text.strip_prefix(r"\\?\").unwrap_or(text);
        Ok(text.to_owned())
    }

    pub fn rename(&self, card: &VideoCard, stem: &str) -> Result<()> {
        let (_, ext) = card
            .rel_path
            .rsplit_once('.')
            .ok_or(ErrorKind::InvalidInput)?;
        let name = format!("{stem}.{ext}");
        if !valid_name(stem) || !valid_name(&name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.move_to(card, &card.rel_dir, &name)
    }

    pub fn move_file(&self, card: &VideoCard, dir: &str) -> Result<()> {
        let name = card
            .rel_path
            .rsplit('/')
            .next()
            .ok_or(ErrorKind::InvalidInput)?;
        self.move_to(card, dir, name)
    }

    fn move_to(&self, card: &VideoCard, dir: &str, name: &str) -> Result<()> {
        let dest = self.folder(dir)?.join(name);
        let target = join(dir, name);
        if target == card.rel_path || dest.try_exists()? {
            return Err(ErrorKind::AlreadyExists.into());
        }
        self.db.relocate(card, Some(&target), || {
            let file = self.source(card)?;
            if self.folder(dir)?.join(name) != dest {
                return Err(ErrorKind::NotFound.into());
            }
            native::rename_exclusive(&file, &dest)
        })
    }

    pub fn recycle(&self, card: &VideoCard) -> Result<()> {
        self.recycle_with(card, native::recycle)
    }

    fn recycle_with(
        &self,
        card: &VideoCard,
        trash: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<()> {
        self.db.relocate(card, None, || {
            let path = self.source(card)?;
            trash(&path)?;
            if path.try_exists()? {
                return Err(io::Error::other("File was not recycled"));
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common;
    use crate::{db::FeedQuery, scanner::scan_directory};

    #[cfg(target_os = "macos")]
    #[test]
    fn file_commands_on_startup_disk_can_reach_users_but_not_other_mounts() {
        // A whole-disk library uses the system UUID. /Users is a firmlink
        // into its paired Data volume, unlike disks mounted under /Volumes.
        let root = Path::new("/");
        let users = Path::new("/Users");
        assert_eq!(directory(root, "Users", None).unwrap(), users);
        assert!(directory(root, "Users", Some(users)).is_err());
        assert!(directory(root, "Volumes", None).is_err());
        assert!(directory(root, "System/Volumes/Data", None).is_err());
        assert!(directory(root, "Users/../System", None).is_err());
    }

    #[test]
    fn file_commands_keep_history_notes_thumbnail_and_directories() {
        let tmp = common::Temp::new();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let root = tmp.path();
        fs::write(root.join("01.Mp4"), b"contents").unwrap();
        scan_directory(root, &db).unwrap();
        let job = db.next_pending_job().unwrap().unwrap();
        db.finish_job(&job, 9999, "1.jpg").unwrap();
        db.save_position(job.video_id, 1234).unwrap();
        db.add_note(job.video_id, 1234, "mark").unwrap();
        let saved = db.library_root().unwrap().unwrap();
        let excluded = root.join(".cache");
        let files = LibraryFiles::open(&db, &saved, &excluded).unwrap();
        files.create("", "Новая").unwrap();
        files.create("Новая", "Мои видео").unwrap();
        assert!(files.create("", "Новая").is_err());
        assert_eq!(files.children("Новая").unwrap(), ["Мои видео"]);
        assert_eq!(db.child_folders("", "").unwrap()[0].count, 0);
        assert!(db.child_folders("", "other").unwrap().is_empty());
        let video = db.video_card(job.video_id).unwrap().unwrap();
        let token = video.file_token();
        assert!(files.card("01.Mp4", "1:1:0").is_err());
        let absolute = files.absolute(&video).unwrap();
        assert!(Path::new(&absolute).is_absolute());
        assert_eq!(fs::read(absolute).unwrap(), b"contents");
        files.rename(&video, "Сцена 2").unwrap();
        assert!(files.card("01.Mp4", &token).is_err());
        let card = files.card("Сцена 2.Mp4", &token).unwrap();
        files.move_file(&card, "Новая/Мои видео").unwrap();
        scan_directory(root, &db).unwrap();
        let moved = files.card("Новая/Мои видео/Сцена 2.Mp4", &token).unwrap();
        assert_eq!(moved.title, "Сцена 2");
        assert_eq!(moved.rel_dir, "Новая/Мои видео");
        assert_eq!(moved.added_at, video.added_at);
        assert_eq!(moved.position_ms, Some(1234));
        assert_eq!(moved.thumb_path.as_deref(), Some("1.jpg"));
        assert_eq!(db.notes(moved.id).unwrap()[0].body, "mark");
        assert_eq!(
            db.count_feed(&FeedQuery {
                search: "сцена".into(),
                ..Default::default()
            })
            .unwrap(),
            1
        );
        assert_eq!(db.child_folders("", "").unwrap()[0].count, 1);
        assert!(db.next_pending_job().unwrap().is_none());
        let file = root.join(&moved.rel_path);
        assert!(
            files
                .recycle_with(&moved, |_| Err(ErrorKind::PermissionDenied.into()))
                .is_err()
        );
        assert!(file.is_file());
        assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 1);
        // Keep tests out of the user's real system trash.
        let bin = root.join("recycled.data");
        files
            .recycle_with(&moved, |source| fs::rename(source, &bin))
            .unwrap();
        let recent = FeedQuery {
            continuing: true,
            ..Default::default()
        };
        assert_eq!(db.count_feed(&recent).unwrap(), 0);
        assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 0);
        fs::rename(&bin, &file).unwrap();
        scan_directory(root, &db).unwrap();
        assert_eq!(db.count_feed(&recent).unwrap(), 1);
        assert_eq!(db.position(moved.id).unwrap(), Some(1234));
    }

    #[test]
    fn file_commands_reject_escape_replacements_links_and_collisions() {
        let tmp = common::Temp::new();
        let root = tmp.path().join("media");
        fs::create_dir(&root).unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let path = root.join("clip.mp4");
        fs::write(&path, b"data").unwrap();
        scan_directory(&root, &db).unwrap();
        let saved = db.library_root().unwrap().unwrap();
        let excluded = root.join("Frame");
        fs::create_dir(&excluded).unwrap();
        let files = LibraryFiles::open(&db, &saved, &excluded).unwrap();
        let card = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
        for bad in [
            "..", ".", "a/b", r"..\out", "C:", "file.", "", "a:stream", "COM2", "NUL", "lpt1.txt",
            " bad",
        ] {
            assert!(files.create("", bad).is_err(), "{bad}");
            assert!(files.rename(&card, bad).is_err(), "{bad}");
        }
        assert!(files.create("", "node_modules").is_err());
        assert!(files.create("..", "Bad").is_err());
        assert!(files.move_file(&card, "Frame").is_err());
        assert!(files.move_file(&card, "../other").is_err());
        #[cfg(target_os = "macos")]
        {
            std::os::unix::fs::symlink(tmp.path(), root.join("outside")).unwrap();
            assert!(files.move_file(&card, "outside").is_err());
            assert!(files.create("outside", "Bad").is_err());
        }
        let other = root.join("other.mp4");
        fs::write(&other, b"keep").unwrap();
        assert!(files.rename(&card, "other").is_err());
        assert_eq!(fs::read(other).unwrap(), b"keep");
        fs::write(&path, b"changed").unwrap();
        assert!(files.rename(&card, "bad").is_err());
        assert!(
            files
                .recycle_with(&card, |_| panic!("replaced file"))
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), b"changed");
        assert_eq!(
            db.video_card(card.id).unwrap().unwrap().rel_path,
            card.rel_path
        );
    }
}
