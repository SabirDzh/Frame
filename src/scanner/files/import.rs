//! A network job never gets to choose a local path. Bind the destination to
//! the selected directory before the download, then re-check before publishing.
use super::{LibraryFiles, directory, join, native, valid_name};
use crate::{
    config,
    scanner::{db_error, dir_id, source_file},
    volume,
};
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

pub struct Destination {
    root: PathBuf,
    exclude: PathBuf,
    relative: String,
    identity: (u64, u64),
}

impl LibraryFiles<'_> {
    pub fn destination(&self, dir: &str) -> io::Result<Destination> {
        let path = self.folder(dir)?;
        if !native::writable(&path) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(Destination {
            root: self.root.clone(),
            exclude: self.exclude.to_owned(),
            relative: dir.into(),
            identity: dir_id(&path, &path.symlink_metadata()?)?,
        })
    }

    pub fn publish_download(&self, pending: Pending) -> io::Result<(String, Option<i64>)> {
        let target = &pending.target;
        if target.root != self.root || target.exclude != self.exclude {
            return Err(ErrorKind::NotFound.into());
        }
        let folder = target.checked()?;
        pending.check()?;
        for i in 1..=999 {
            let suffix = if i == 1 {
                String::new()
            } else {
                format!(" ({i})")
            };
            let name = format!("{}{suffix}.{}", pending.stem, pending.extension);
            if !valid_name(&name) {
                return Err(ErrorKind::InvalidInput.into());
            }
            match native::rename_exclusive(&pending.temp, &folder.join(&name)) {
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                other => other?,
            }
            let rel = join(&target.relative, &name);
            // Once published, a transient database fault must not invite the
            // user to download the same file twice. Reconcile on the next scan.
            let indexed = source_file(&self.root, &rel).and_then(|(_, (size, mtime))| {
                self.db
                    .upsert_scanned_file(&rel, size, mtime)
                    .map_err(db_error)
            });
            return Ok((rel, indexed.ok()));
        }
        Err(ErrorKind::AlreadyExists.into())
    }
}

/// Only a freshly assembled file owned by the download job may be moved.
/// The source is revalidated after the worker releases its reservation.
pub struct PreparedDownload {
    path: PathBuf,
    identity: (u64, u64),
}

impl PreparedDownload {
    pub(in crate::scanner) fn new(path: PathBuf) -> io::Result<Self> {
        config::check_output(&path)?;
        let identity = dir_id(&path, &path.symlink_metadata()?)?;
        Ok(Self { path, identity })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn check(&self) -> io::Result<()> {
        config::check_output(&self.path)?;
        let parent = self.path.parent().ok_or(ErrorKind::InvalidInput)?;
        if volume::local_directory(parent)? != parent
            || dir_id(&self.path, &self.path.symlink_metadata()?)? != self.identity
        {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(())
    }
}

pub struct Pending {
    target: Destination,
    temp: PathBuf,
    identity: (u64, u64),
    stem: String,
    extension: &'static str,
}

impl Pending {
    fn check(&self) -> io::Result<()> {
        let meta = self.temp.symlink_metadata()?;
        if !meta.is_file() || volume::is_link(&meta) || dir_id(&self.temp, &meta)? != self.identity
        {
            return Err(ErrorKind::NotFound.into());
        }
        config::check_output(&self.temp)
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        if self.target.checked().is_ok() && self.check().is_ok() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

fn safe_title(title: &str) -> String {
    let mut name = String::new();
    for c in title.chars() {
        if name.len() + c.len_utf8() > 176 {
            break;
        }
        if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
            continue;
        }
        name.push(if "/\\:*?\"<>|".contains(c) { '_' } else { c });
    }
    let stem = name.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if valid_name(stem) {
        stem.into()
    } else {
        "Video".into()
    }
}

impl Destination {
    fn checked(&self) -> io::Result<PathBuf> {
        let folder = directory(&self.root, &self.relative, Some(&self.exclude))?;
        if dir_id(&folder, &folder.symlink_metadata()?)? != self.identity {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(folder)
    }

    pub fn stage(
        self,
        prepared: PreparedDownload,
        title: &str,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<Pending> {
        self.stage_with(prepared, title, cancel, native::rename_exclusive)
    }

    fn stage_with(
        self,
        prepared: PreparedDownload,
        title: &str,
        cancel: &dyn Fn() -> bool,
        rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<Pending> {
        let source = prepared.path();
        let extension = match source.extension().and_then(|s| s.to_str()) {
            Some("mp4") => "mp4",
            Some("mkv") => "mkv",
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        prepared.check()?;
        if cancel() {
            return Err(ErrorKind::Interrupted.into());
        }
        let folder = self.checked()?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = folder.join(format!(".frame-{}-{nonce}.part", std::process::id()));
        // Exclusive rename never overwrites an existing entry and never
        // silently copies on Windows. The source belongs to Scratch.
        if self.identity.0 == prepared.identity.0 {
            // Windows FlushFileBuffers requires a writable handle.
            fs::OpenOptions::new()
                .read(true)
                .write(cfg!(windows))
                .open(source)?
                .sync_all()?;
            if cancel() {
                return Err(ErrorKind::Interrupted.into());
            }
            // Flushing a large output can take time. Revalidate both ends
            // after it, before moving any directory entry.
            prepared.check()?;
            self.checked()?;
            match rename(source, &temp) {
                Ok(()) => {
                    let pending = Pending {
                        identity: prepared.identity,
                        temp,
                        target: self,
                        stem: safe_title(title),
                        extension,
                    };
                    pending.check()?;
                    if cancel() {
                        return Err(ErrorKind::Interrupted.into());
                    }
                    return Ok(pending);
                }
                Err(err) if err.kind() == ErrorKind::CrossesDevices => {}
                Err(err) => return Err(err),
            }
        }
        let mut input = fs::File::open(source)?;
        let mut output = fs::File::create_new(&temp)?;
        let pending = Pending {
            identity: dir_id(&temp, &output.metadata()?)?,
            temp,
            target: self,
            stem: safe_title(title),
            extension,
        };
        let mut buf = vec![0; 512 * 1024];
        loop {
            if cancel() {
                return Err(ErrorKind::Interrupted.into());
            }
            let count = input.read(&mut buf)?;
            if count == 0 {
                break;
            }
            output.write_all(&buf[..count])?;
        }
        output.sync_all()?;
        Ok(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common::Temp, db::Db, volume::save_root};

    #[test]
    fn download_cross_device_copy_preserves_source_and_cleans_up_on_cancel() {
        let tmp = Temp::new();
        let root = tmp.path().join("media");
        fs::create_dir(&root).unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let saved = save_root(&root).unwrap();
        db.save_library_root(&saved).unwrap();
        let base = tmp.path().join("app");
        let files = LibraryFiles::open(&db, &saved, &base).unwrap();
        let source = tmp.path().join("ready.mkv");
        let bytes = vec![47; 512 * 1024 + 8];
        fs::write(&source, &bytes).unwrap();
        let copy = |cancel: &dyn Fn() -> bool| {
            files.destination("").unwrap().stage_with(
                PreparedDownload::new(source.clone()).unwrap(),
                "Import",
                cancel,
                |_, _| Err(ErrorKind::CrossesDevices.into()),
            )
        };
        let calls = std::cell::Cell::new(0);
        let cancelled = copy(&|| {
            calls.set(calls.get() + 1);
            calls.get() > 3
        });
        assert!(matches!(cancelled, Err(e) if e.kind() == ErrorKind::Interrupted));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let pending = copy(&|| false).unwrap();
        let (rel, _) = files.publish_download(pending).unwrap();
        assert_eq!(fs::read(root.join(rel)).unwrap(), bytes);
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }

    #[test]
    fn download_confines_titles_and_does_not_replace_existing_files() {
        let tmp = Temp::new();
        let root = tmp.path().join("media");
        fs::create_dir_all(root.join("Фильмы")).unwrap();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let saved = save_root(&root).unwrap();
        db.save_library_root(&saved).unwrap();
        let base = tmp.path().join("app");
        let files = LibraryFiles::open(&db, &saved, &base).unwrap();
        let source = tmp.path().join("ready.mp4");
        fs::write(&source, b"download").unwrap();
        assert!(files.destination("../").is_err());
        assert_eq!(safe_title("NUL"), "Video");
        assert!(!safe_title("../a/\\b\u{202e}").contains(['/', '\\', '\u{202e}']));
        let before = root.join("Фильмы/Кино.mp4");
        fs::write(&before, b"existing").unwrap();
        let stage = || {
            files
                .destination("Фильмы")
                .unwrap()
                .stage(
                    PreparedDownload::new(source.clone()).unwrap(),
                    "Кино",
                    &|| false,
                )
                .unwrap()
        };
        let original = dir_id(&source, &source.metadata().unwrap()).unwrap();
        let file = stage();
        assert_eq!(file.identity, original);
        assert!(!source.exists());
        assert_eq!(db.queue_counts().unwrap().pending, 0);
        let (rel, id) = files.publish_download(file).unwrap();
        assert_eq!(rel, "Фильмы/Кино (2).mp4");
        assert_eq!(db.video_card(id.unwrap()).unwrap().unwrap().rel_path, rel);
        assert_eq!(fs::read(root.join(rel)).unwrap(), b"download");
        assert_eq!(fs::read(before).unwrap(), b"existing");
        fs::write(&source, b"download").unwrap();
        let old = PreparedDownload::new(source.clone()).unwrap();
        fs::rename(&source, tmp.path().join("old.mp4")).unwrap();
        fs::write(&source, b"replacement").unwrap();
        assert!(
            files
                .destination("Фильмы")
                .unwrap()
                .stage(old, "Кино", &|| false)
                .is_err()
        );
        assert_eq!(fs::read(&source).unwrap(), b"replacement");
        assert!(
            files
                .destination("Фильмы")
                .unwrap()
                .stage(
                    PreparedDownload::new(source.clone()).unwrap(),
                    "Кино",
                    &|| true
                )
                .is_err()
        );
        assert_eq!(fs::read_dir(root.join("Фильмы")).unwrap().count(), 2);
        assert!(source.is_file());
        let calls = std::cell::Cell::new(0);
        let result = files.destination("Фильмы").unwrap().stage(
            PreparedDownload::new(source.clone()).unwrap(),
            "Кино",
            &|| {
                calls.set(calls.get() + 1);
                calls.get() == 3
            },
        );
        assert!(matches!(result, Err(e) if e.kind() == ErrorKind::Interrupted));
        assert_eq!(fs::read_dir(root.join("Фильмы")).unwrap().count(), 2);
        fs::write(&source, b"download").unwrap();
        let stale = files.destination("Фильмы").unwrap();
        fs::rename(root.join("Фильмы"), root.join("old")).unwrap();
        fs::create_dir(root.join("Фильмы")).unwrap();
        assert!(
            stale
                .stage(
                    PreparedDownload::new(source.clone()).unwrap(),
                    "Кино",
                    &|| false
                )
                .is_err()
        );
        assert_eq!(fs::read_dir(root.join("Фильмы")).unwrap().count(), 0);
    }
}
