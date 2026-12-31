//! Operations on the VOT cache share an OS lock. A crash releases the lock
//! without requiring a PID guess or access to the user's Disk account.
mod rdb;
use super::{
    Result,
    vot::{directory, storage},
};
use local_video_library::{locale::tr, volume};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(super) struct Cache {
    pub dir: PathBuf,
    _lock: fs::File,
}
const LIMIT: u64 = 1024 * 1024 * 1024;

fn asset(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(key, ext)| {
        matches!(ext, "mp3" | "srt")
            && key.len() == 64
            && key.bytes().all(|b| b.is_ascii_hexdigit())
    })
}
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn timestamp(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|v| v.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}
fn open_file(path: &Path) -> io::Result<fs::File> {
    if !path.symlink_metadata()?.is_file() || path.canonicalize()? != path {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = fs::File::open(path)?;
    local_video_library::config::single_link(&file)?;
    Ok(file)
}
// The OS cache lock serializes writers. The temporary file is always
// created exclusively and in the same directory as the destination.
fn replace(path: &Path, write: impl FnOnce(&mut fs::File) -> io::Result<()>) -> io::Result<()> {
    let tmp = path.with_extension("frame-part");
    if tmp.symlink_metadata().is_ok_and(|m| m.is_file()) {
        fs::remove_file(&tmp)?;
    }
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.write(true).read(true).create_new(true).open(&tmp)?;
    let result = write(&mut out).and_then(|_| out.sync_all());
    drop(out);
    let result = result.and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub(super) fn owner(root: &local_video_library::db::SavedLibraryRoot, id: i64) -> String {
    use sha2::{Digest, Sha256};
    let identity = format!(
        "{}:{}:{}:{id}",
        root.volume_guid, root.volume_serial, root.relative_root
    );
    super::vot::hex(&Sha256::digest(identity))[..32].to_owned()
}

// A live entry always has at least one hit. Keep a tombstone until
// the next snapshot, so LFU never has to rewrite large RDBs on a cache hit.
const RETIRED: (u64, u64) = (0, 0);
type Usage = BTreeMap<String, (u64, u64)>;
impl Cache {
    pub fn scoped(&self, owner: &str, legacy: &str) -> Result<String> {
        if owner.is_empty() {
            return Ok(legacy.to_owned());
        }
        let key = format!("{owner}{}", &legacy[..32]);
        for ext in ["mp3", "srt"] {
            let old = self.dir.join(format!("{legacy}.{ext}"));
            let new = self.dir.join(format!("{key}.{ext}"));
            if old.symlink_metadata().is_ok()
                && new
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                open_file(&old).map_err(|_| storage())?;
                let previous = format!("{legacy}.{ext}");
                let mut usage = self.usage();
                if let Some(hits) = usage.get(&previous).copied() {
                    usage.insert(format!("{key}.{ext}"), hits);
                }
                usage.insert(previous, RETIRED);
                self.save_usage(&usage)?;
                fs::rename(old, new).map_err(|_| storage())?;
            }
        }
        Ok(key)
    }
    fn usage(&self) -> Usage {
        let mut data = String::new();
        if let Ok(file) = open_file(&self.dir.join("frequency")) {
            let _ = file.take(8 * 1024 * 1024).read_to_string(&mut data);
        }
        data.lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let name = fields.next().filter(|n| asset(n))?;
                Some((
                    name.into(),
                    (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?),
                ))
            })
            .collect()
    }
    fn save_usage(&self, usage: &Usage) -> Result<()> {
        replace(&self.dir.join("frequency"), |out| {
            for (file, (hits, time)) in usage {
                writeln!(out, "{file} {hits} {time}")?;
            }
            Ok(())
        })
        .map_err(|_| storage())
    }
    pub fn hit(&self, key: &str, voice: bool, subs: bool) -> Result<()> {
        let mut usage = self.usage();
        for (used, ext) in [(voice, "mp3"), (subs, "srt")] {
            if used {
                let counter = usage.entry(format!("{key}.{ext}")).or_default();
                *counter = (counter.0.saturating_add(1), now());
            }
        }
        self.save_usage(&usage)
    }
    pub fn remove(&self, matches: impl Fn(&str) -> bool, audio: bool, text: bool) -> Result<usize> {
        let mut usage = self.usage();
        let selected = |name: &str| {
            asset(name) && matches(&name[..64]) && if name.ends_with(".mp3") { audio } else { text }
        };
        self.prune(selected).map_err(|_| storage())?;
        let mut count = 0;
        for entry in fs::read_dir(&self.dir).map_err(|_| storage())? {
            let entry = entry.map_err(|_| storage())?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !selected(&name) {
                continue;
            }
            open_file(&entry.path()).map_err(|_| storage())?;
            fs::remove_file(entry.path()).map_err(|_| storage())?;
            usage.remove(&name);
            count += 1;
        }
        if count != 0 {
            self.save_usage(&usage)?;
        }
        Ok(count)
    }

    pub fn open(base: &Path) -> Result<Self> {
        if volume::local_directory(base).ok().as_deref() != Some(base) {
            return Err(storage());
        }
        let dir = base.join("vot-cache");
        if let Err(e) = directory(&dir)
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(storage());
        }
        if volume::local_directory(&dir).ok().as_ref() != Some(&dir) {
            return Err(storage());
        }
        let path = dir.join(".lock");
        let file = match fs::File::create_new(&path) {
            Ok(f) => f,
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && path
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.len() == 0)
                    && path.canonicalize().ok() == Some(path.clone()) =>
            {
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .map_err(|_| storage())?
            }
            Err(_) => return Err(storage()),
        };
        file.try_lock().map_err(|_| {
            tr(
                "Дождитесь завершения задания VOT.",
                "Wait for the current VOT job.",
            )
        })?;
        Ok(Self { dir, _lock: file })
    }

    pub fn sweep(&self, keep: &str) -> Result<u64> {
        self.limit(keep, LIMIT)
    }
    fn limit(&self, keep: &str, limit: u64) -> Result<u64> {
        let mut usage = self.usage();
        let mut evict = std::collections::BTreeSet::new();
        let mut files = Vec::new();
        let mut total = 0u64;
        for entry in fs::read_dir(&self.dir).map_err(|_| storage())? {
            let entry = entry.map_err(|_| storage())?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = entry.path();
            let ty = entry.file_type().map_err(|_| storage())?;
            if ty.is_dir()
                && scratch_name(&name)
                && volume::local_directory(&path).ok().as_ref() == Some(&path)
            {
                // Remove only Frame's files in interrupted workspaces. Never
                // descend into arbitrary subdirectories of a legacy workspace.
                for part in ["audio.mp4", "track.mp3", "track.srt", "client.mjs"] {
                    let p = path.join(part);
                    if p.symlink_metadata().is_ok_and(|m| m.is_file()) {
                        fs::remove_file(p).map_err(|_| storage())?;
                    }
                }
                let deno = path.join("deno");
                if volume::local_directory(&deno).ok().as_ref() == Some(&deno) {
                    fs::remove_dir_all(deno).map_err(|_| storage())?;
                }
                let _ = fs::remove_dir(path);
                continue;
            }
            if !ty.is_file() {
                continue;
            }
            // The cache lock excludes live writers. An interrupted replacement
            // can otherwise leave a second copy with deleted translations.
            if name == "translations.frame-part"
                || name == "frequency.frame-part"
                || name.strip_suffix(".frame-part").is_some_and(|key| {
                    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                fs::remove_file(path).map_err(|_| storage())?;
                continue;
            }
            if asset(&name) && path.canonicalize().ok().as_ref() == Some(&path) {
                let meta = entry.metadata().map_err(|_| storage())?;
                total = total.saturating_add(meta.len());
                if &name[..64] != keep {
                    let (hits, last) = usage.get(&name).copied().unwrap_or_default();
                    files.push((hits, last, timestamp(&meta), meta.len(), name, path));
                }
            }
        }
        files.sort_unstable();
        for (_, _, _, size, name, _) in files {
            if total <= limit {
                break;
            }
            evict.insert(name);
            total = total.saturating_sub(size);
        }
        if !evict.is_empty() {
            for name in &evict {
                usage.insert(name.clone(), RETIRED);
            }
            self.save_usage(&usage)?;
            for name in evict {
                fs::remove_file(self.dir.join(name)).map_err(|_| storage())?;
            }
        }
        Ok(total)
    }
}
fn scratch_name(name: &str) -> bool {
    name.strip_prefix("tmp-")
        .and_then(|v| v.split_once('-'))
        .is_some_and(|(pid, stamp)| {
            pid.parse::<u32>().is_ok()
                && (16..=21).contains(&stamp.len())
                && stamp.bytes().all(|v| v.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vot_cache_recovers_interrupted_audio_and_protects_active_jobs() {
        let t = crate::common::Temp::new();
        let c = Cache::open(t.path()).unwrap();
        assert!(Cache::open(t.path()).is_err());
        let d = c.dir.join("tmp-234-1767204000000000000");
        fs::create_dir(&d).unwrap();
        fs::write(d.join("audio.mp4"), "private").unwrap();
        let pending = c.dir.join(format!("pending-{}", "1".repeat(32)));
        fs::write(&pending, "id").unwrap();
        let interrupted = c.dir.join("translations.frame-part");
        fs::write(&interrupted, "interrupted").unwrap();
        let foreign = c.dir.join("notes.mp3");
        fs::write(&foreign, "mine").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(t.path(), c.dir.join("tmp-345-1767204000000000000")).unwrap();
        let f = c.dir.join(format!("{}.mp3", "a".repeat(64)));
        fs::File::create_new(&f)
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        assert_eq!(c.sweep("").unwrap(), 0);
        assert!(!d.exists() && !f.exists() && !interrupted.exists());
        fs::write(&f, "voice").unwrap();
        assert_eq!(c.sweep("").unwrap(), 5);
        assert_eq!(c.remove(|_| true, true, true).unwrap(), 1);
        assert!(foreign.is_file() && pending.is_file());
    }
}
