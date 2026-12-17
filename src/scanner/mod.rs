pub mod media_tools;
pub mod worker;

use crate::{
    db::{Db, DbError, valid_relative},
    volume::{check_local_path, is_link},
};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub const ALLOWED_EXTENSIONS: [&str; 9] = [
    "mp4", "mkv", "avi", "mov", "webm", "wmv", "flv", "m4v", "ts",
];

pub type ScanError = io::Error;
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanStats {
    pub matched: u64,
    pub directories: u64,
    pub skipped: u64,
}

pub(super) fn db_error(e: DbError) -> io::Error {
    io::Error::other(e)
}

pub fn scan_directory(root: &Path, db: &Db) -> Result<ScanStats, ScanError> {
    let saved = crate::volume::save_root(root)?;
    db.save_library_root(&saved).map_err(db_error)?;
    scan(root, db, None, |_| Ok(()))
}

fn allowed(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ALLOWED_EXTENSIONS
                .iter()
                .any(|a| ext.eq_ignore_ascii_case(a))
        })
}

fn canonical_entry(root: &Path, path: &Path) -> io::Result<(PathBuf, fs::Metadata)> {
    let meta = path.symlink_metadata()?;
    // Reject links before following them, including reparse points targeting remote shares.
    if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
        return Err(io::Error::other("Link or special file"));
    }
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(root) {
        return Err(io::Error::other("Outside library"));
    }
    Ok((canonical, meta))
}

fn fingerprint(meta: &fs::Metadata) -> io::Result<(i64, i64)> {
    let size = i64::try_from(meta.len()).map_err(io::Error::other)?;
    let ns = match meta.modified()?.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Ok((size, i64::try_from(ns).map_err(io::Error::other)?))
}

// A database value is never a capability to open an arbitrary path. Re-check each component.
pub(super) fn source_file(root: &Path, rel: &str) -> io::Result<(PathBuf, (i64, i64))> {
    if !valid_relative(rel) || !allowed(Path::new(rel)) {
        return Err(io::Error::other("Invalid relative video path"));
    }
    let mut path = root.to_path_buf();
    for component in rel.split('/') {
        path.push(component);
        if is_link(&path.symlink_metadata()?) {
            return Err(io::Error::other("Link in video path"));
        }
    }
    let (path, meta) = canonical_entry(root, &path)?;
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok((path, fingerprint(&meta)?))
}

fn scan(
    root: &Path,
    db: &Db,
    exclude: Option<&Path>,
    mut checkpoint: impl FnMut(u64) -> io::Result<()>,
) -> io::Result<ScanStats> {
    check_local_path(root)?;
    let root = root.canonicalize()?;
    if !root.is_dir() || exclude.is_some_and(|data| root.starts_with(data)) {
        return Err(io::Error::other("Invalid source directory"));
    }
    let mut pending = vec![root.clone()];
    let mut seen = HashSet::new();
    let mut stats = ScanStats::default();
    while let Some(dir) = pending.pop() {
        checkpoint(stats.matched)?;
        let entries = (|| {
            let (dir, metadata) = canonical_entry(&root, &dir)?;
            let id = dir_id(&dir, &metadata)?;
            if !seen.insert(id) {
                return Err(io::Error::other("Repeated directory"));
            }
            fs::read_dir(dir)
        })();
        let entries = match entries {
            Ok(iter) => iter,
            Err(e) if dir == root => return Err(e),
            Err(_) => {
                stats.skipped += 1;
                continue;
            }
        };
        stats.directories += 1;
        for entry in entries {
            checkpoint(stats.matched)?;
            let result = entry.and_then(|e| canonical_entry(&root, &e.path()));
            let Ok((path, metadata)) = result else {
                stats.skipped += 1;
                continue;
            };
            if exclude.is_some_and(|data| path.starts_with(data)) {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !allowed(&path) {
                continue;
            }
            let rel = path
                .strip_prefix(&root)
                .expect("canonical_entry checked containment");
            let Some(name) = rel.to_str() else {
                stats.skipped += 1;
                continue;
            };
            #[cfg(windows)]
            let name = &name.replace('\\', "/");
            let Ok((size, mtime)) = fingerprint(&metadata) else {
                stats.skipped += 1;
                continue;
            };
            if !valid_relative(name) {
                stats.skipped += 1;
                continue;
            }
            db.upsert_scanned_file(name, size, mtime)
                .map_err(db_error)?;
            stats.matched += 1;
        }
    }
    checkpoint(stats.matched)?;
    Ok(stats)
}

#[cfg(unix)]
fn dir_id(_path: &Path, metadata: &fs::Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn dir_id(path: &Path, _metadata: &fs::Metadata) -> io::Result<(u64, u64)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };
    let handle = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The Rust File owns this read-attributes-only directory handle for the duration of the call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber as u64,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}
