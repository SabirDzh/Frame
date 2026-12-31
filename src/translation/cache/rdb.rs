//! A small subset of Valkey RDB. Only uncompressed string keys in DB 0.
//! Never launch a server, bind a port or copy credentials, scratch or pending files.
use super::{Cache, LIMIT, asset, open_file, replace, timestamp};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
};

const NAME: &str = "translations.rdb";
const HEADER: &[u8] = b"REDIS0009\xfe\x00\x00\x0eframe:manifest\x80";
const DAY: u64 = 86400;
const MAX_MANIFEST: u64 = 8 * 1024 * 1024;
const MAX_TOTAL: u64 = LIMIT + 400 * 1024 * 1024;

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    size: u64,
    modified: u128,
    hash: String,
}
fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn entries(file: &mut fs::File) -> io::Result<Vec<Entry>> {
    let mut prefix = [0; HEADER.len()];
    file.read_exact(&mut prefix)?;
    let mut size = [0; 4];
    file.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as u64;
    if prefix != HEADER
        || size > MAX_MANIFEST
        || file.metadata()?.len() > MAX_TOTAL + MAX_MANIFEST * 2
    {
        return Err(bad());
    }
    let mut body = String::new();
    file.take(size).read_to_string(&mut body)?;
    if body.len() as u64 != size {
        return Err(bad());
    }
    let mut list = Vec::<Entry>::new();
    let mut total = 0u64;
    for line in body.lines() {
        let mut fields = line.split(' ');
        let name = fields.next().filter(|n| asset(n)).ok_or_else(bad)?;
        let len = fields.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let modified = fields.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let hash = fields
            .next()
            .filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(bad)?;
        total = total
            .checked_add(len)
            .filter(|n| *n <= MAX_TOTAL)
            .ok_or_else(bad)?;
        if len > 384 * 1024 * 1024
            || fields.next().is_some()
            || list.last().is_some_and(|e| e.name.as_str() >= name)
        {
            return Err(bad());
        }
        list.push(Entry {
            name: name.into(),
            size: len,
            modified,
            hash: hash.into(),
        });
    }
    let expected = file.stream_position()?
        + total
        + list.iter().map(|e| record(e).len() as u64).sum::<u64>()
        + 9;
    if file.metadata()?.len() != expected {
        return Err(bad());
    }
    Ok(list)
}

// Valkey's RDB checksum is CRC64-Jones, little endian, initial value zero.
const TABLE: [u64; 256] = {
    let mut t = [0; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u64;
        let mut i = 0;
        while i < 8 {
            c = (c >> 1) ^ if c & 1 != 0 { 0x95ac9329ac4bc9b5 } else { 0 };
            i += 1;
        }
        t[n] = c;
        n += 1;
    }
    t
};
#[derive(Default)]
struct Crc(u64);
impl Crc {
    fn add(&mut self, data: &[u8]) {
        for &b in data {
            self.0 = TABLE[(b ^ self.0 as u8) as usize] ^ (self.0 >> 8);
        }
    }
}
fn digest(file: &mut impl Read) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(crate::translation::vot::hex(&hash.finalize()))
}
fn record(entry: &Entry) -> Vec<u8> {
    let mut key = vec![0, 0x40, entry.name.len() as u8];
    key.extend_from_slice(entry.name.as_bytes());
    key.push(0x80);
    key.extend_from_slice(&(entry.size as u32).to_be_bytes());
    key
}
fn validate(file: &mut fs::File) -> io::Result<()> {
    let len = file.metadata()?.len().checked_sub(8).ok_or_else(bad)?;
    file.rewind()?;
    let mut crc = Crc::default();
    let mut buf = vec![0; 128 * 1024];
    let mut body = file.take(len);
    while body.limit() > 0 {
        let n = body.read(&mut buf)?;
        if n == 0 {
            return Err(bad());
        }
        crc.add(&buf[..n]);
    }
    let mut tail = [0; 8];
    file.read_exact(&mut tail)?;
    if tail != crc.0.to_le_bytes() {
        return Err(bad());
    }
    Ok(())
}

impl Cache {
    pub(crate) fn has_snapshot(&self) -> bool {
        self.dir
            .join(NAME)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    }
    pub(crate) fn seconds_until_backup(&self, now: u64) -> u64 {
        let Ok(file) = open_file(&self.dir.join(NAME)) else {
            return 0;
        };
        let Ok(meta) = file.metadata() else { return 0 };
        let modified = (timestamp(&meta) / 1_000_000_000) as u64;
        if modified > now {
            0
        } else {
            DAY.saturating_sub(now - modified)
        }
    }
    pub(super) fn invalidate(&self) -> io::Result<()> {
        match fs::remove_file(self.dir.join(NAME)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    // A user deleting one translation should not lose backup coverage for
    // unrelated videos. Rewrite only the surviving records in the snapshot.
    pub(super) fn prune(&self, remove: impl Fn(&str) -> bool) -> io::Result<()> {
        let path = self.dir.join(NAME);
        let mut file = match open_file(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let Ok(all) = entries(&mut file) else {
            drop(file);
            return self.invalidate();
        };
        let mut offsets = std::collections::BTreeMap::new();
        let mut offset = file.stream_position()?;
        let mut kept = Vec::new();
        let count = all.len();
        for entry in all {
            offset += record(&entry).len() as u64;
            let position = offset;
            offset += entry.size;
            if !remove(&entry.name) {
                offsets.insert(entry.name.clone(), position);
                kept.push(entry);
            }
        }
        if kept.len() == count {
            return Ok(());
        }
        if kept.is_empty() {
            drop(file);
            return self.invalidate();
        }
        // Removing a track should not postpone the scheduled daily backup.
        let modified = file.metadata()?.modified()?;
        write_snapshot(&path, &kept, Some(modified), move |e| {
            let mut reader = file.try_clone()?;
            reader.seek(SeekFrom::Start(offsets[&e.name]))?;
            Ok(reader)
        })
    }

    /// Missing tracks can only be restored from a complete, verified snapshot.
    /// LFU tombstones and explicit removals take priority over recovery.
    pub(crate) fn restore(&self) -> io::Result<usize> {
        let mut file = match open_file(&self.dir.join(NAME)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let list = entries(&mut file)?;
        let start = file.stream_position()?;
        let usage = self.usage();
        let missing = |entry: &Entry| {
            usage.get(&entry.name) != Some(&super::RETIRED)
                && self
                    .dir
                    .join(&entry.name)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        };
        if !list.iter().any(missing) {
            return Ok(0);
        }
        validate(&mut file)?;
        file.seek(SeekFrom::Start(start))?;
        let mut count = 0;
        for entry in list {
            let expected = record(&entry);
            let mut prefix = vec![0; expected.len()];
            file.read_exact(&mut prefix)?;
            if prefix != expected {
                return Err(bad());
            }
            if !missing(&entry) {
                file.seek(SeekFrom::Current(entry.size as i64))?;
                continue;
            }
            let path = self.dir.join(&entry.name);
            replace(&path, |out| {
                let mut data = (&mut file).take(entry.size);
                if io::copy(&mut data, out)? != entry.size {
                    return Err(bad());
                }
                out.rewind()?;
                if digest(out)? != entry.hash || path.symlink_metadata().is_ok() {
                    return Err(bad());
                }
                Ok(())
            })?;
            count += 1;
        }
        Ok(count)
    }

    pub(crate) fn snapshot(&self, now: u64) -> io::Result<bool> {
        let path = self.dir.join(NAME);
        let old = match open_file(&path) {
            Ok(mut file) => {
                let modified = timestamp(&file.metadata()?) / 1_000_000_000;
                if modified <= now as u128 && now as u128 - modified < DAY as u128 {
                    return Ok(false);
                }
                entries(&mut file).unwrap_or_default()
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut list = Vec::new();
        let mut total = 0u64;
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let Some(name) = item
                .file_name()
                .to_str()
                .filter(|v| asset(v))
                .map(str::to_owned)
            else {
                continue;
            };
            let mut file = open_file(&item.path())?;
            let meta = file.metadata()?;
            let size = meta.len();
            let modified = timestamp(&meta);
            total = total
                .checked_add(size)
                .filter(|n| *n <= MAX_TOTAL)
                .ok_or_else(bad)?;
            if size > 384 * 1024 * 1024 {
                return Err(bad());
            }
            let prior = old
                .binary_search_by(|e| e.name.cmp(&name))
                .ok()
                .map(|i| &old[i]);
            let hash = match prior {
                Some(e) if e.size == size && e.modified == modified && modified != 0 => {
                    e.hash.clone()
                }
                _ => digest(&mut file)?,
            };
            list.push(Entry {
                name,
                size,
                modified,
                hash,
            });
        }
        list.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let same = list.len() == old.len()
            && list
                .iter()
                .zip(&old)
                .all(|(a, b)| a.name == b.name && a.hash == b.hash);
        if list.is_empty() {
            if !same {
                self.invalidate()?;
            }
        } else if !same {
            write_snapshot(&path, &list, None, |e| open_file(&self.dir.join(&e.name)))?;
        }
        let mut usage = self.usage();
        let before = usage.len();
        usage.retain(|_, stats| *stats != super::RETIRED);
        if usage.len() != before {
            self.save_usage(&usage).map_err(io::Error::other)?;
        }
        Ok(!same && !list.is_empty())
    }
}

fn write_snapshot(
    path: &std::path::Path,
    list: &[Entry],
    modified: Option<std::time::SystemTime>,
    source: impl Fn(&Entry) -> io::Result<fs::File>,
) -> io::Result<()> {
    let mut manifest = String::new();
    for e in list {
        use std::fmt::Write;
        writeln!(manifest, "{} {} {} {}", e.name, e.size, e.modified, e.hash).unwrap();
    }
    if manifest.len() as u64 > MAX_MANIFEST {
        return Err(bad());
    }
    replace(path, |out| {
        let mut crc = Crc::default();
        let mut write = |bytes: &[u8]| -> io::Result<()> {
            out.write_all(bytes)?;
            crc.add(bytes);
            Ok(())
        };
        write(HEADER)?;
        write(&(manifest.len() as u32).to_be_bytes())?;
        write(manifest.as_bytes())?;
        let mut buf = vec![0; 128 * 1024];
        for e in list {
            write(&record(e))?;
            let mut f = source(e)?;
            let mut n = e.size;
            let mut h = Sha256::new();
            while n > 0 {
                let len = buf.len().min(n as usize);
                f.read_exact(&mut buf[..len])?;
                h.update(&buf[..len]);
                write(&buf[..len])?;
                n -= len as u64;
            }
            if crate::translation::vot::hex(&h.finalize()) != e.hash {
                return Err(bad());
            }
        }
        // Release the reader before atomic replacement on Windows.
        drop(source);
        write(&[0xff])?;
        out.write_all(&crc.0.to_le_bytes())?;
        if let Some(time) = modified {
            out.set_modified(time)?;
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vot_cache_lfu_and_daily_valkey_rdb() {
        let t = crate::common::Temp::new();
        let c = Cache::open(t.path()).unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let voice = c.dir.join(format!("{a}.mp3"));
        let text = c.dir.join(format!("{b}.srt"));
        fs::write(&voice, "often").unwrap();
        fs::write(&text, "rare").unwrap();
        c.hit(&a, true, false).unwrap();
        c.hit(&a, true, false).unwrap();
        c.hit(&b, false, true).unwrap();
        let now = crate::translation::cache::now();
        assert!(c.snapshot(now).unwrap());
        assert_eq!(c.limit("", 5).unwrap(), 5);
        assert!(voice.exists() && !text.exists());
        fs::remove_file(&voice).unwrap();
        assert_eq!(c.restore().unwrap(), 1);
        assert!(voice.exists() && !text.exists());
        fs::write(&text, "hello").unwrap();
        fs::write(c.dir.join("pending-any"), "test-private").unwrap();
        c.hit(&b, false, true).unwrap();
        assert!(c.snapshot(now + DAY + 10).unwrap());
        let path = c.dir.join(NAME);
        let first = fs::read(&path).unwrap();
        assert!(!first.windows(12).any(|s| s == b"test-private"));
        c.hit(&a, true, false).unwrap();
        assert!(!c.snapshot(now + DAY + 10).unwrap());
        assert_eq!(first, fs::read(&path).unwrap());
        fs::write(&voice, "other").unwrap();
        assert!(!c.snapshot(now + 5).unwrap());
        assert!(c.snapshot(now + DAY + 10).unwrap());
        assert_ne!(first, fs::read(&path).unwrap());
        if let Some(check) = std::env::var_os("LVL_TEST_VALKEY_CHECK") {
            assert!(
                std::process::Command::new(check)
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        fs::remove_file(&voice).unwrap();
        assert_eq!(c.restore().unwrap(), 1);
        assert_eq!(fs::read(&voice).unwrap(), b"other");
        fs::remove_file(&text).unwrap();
        let mut broken = first.clone();
        *broken.last_mut().unwrap() ^= 1;
        fs::write(&path, broken).unwrap();
        assert!(c.restore().is_err() && !text.exists());
        fs::write(&path, first).unwrap();
        c.remove(|k| k == a, true, false).unwrap();
        assert!(path.exists() && !voice.exists());
        assert_eq!(c.restore().unwrap(), 1);
        assert!(text.exists() && !voice.exists());
        c.remove(|k| k == b, false, true).unwrap();
        assert!(!path.exists());
    }
}
