//! Optional, explicit VOT submission. The child sees a canonical video link or a temporary Disk link,
//! language codes and an empty working directory. Never pass a media path,
//! API key, browser profile, system proxy or downloaded local audio.
use super::{Result, Token, cache::Cache, disk};
use local_video_library::{
    locale::tr,
    player::VoiceSource,
    scanner::subtitles::{self, Track},
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime},
};

// Standalone FOSWLY/vot-cli 2.2.0. Hash the executable, not its release archive.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const HASH: &str = "4fac5e08089e56f8b86ab8269f854be70a6a330d33d4e5b73526a09aa31f14c5";
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const HASH: &str = "130a9b67a437a0303e178097a3db9b022edebd6167df19647e1bff1a30b6fb9b";
#[cfg(windows)]
const HASH: &str = "a7737e83fe1327c28d3183246e579bcfee24bbb838589a19f210ad170f900853";
#[cfg(not(any(windows, target_os = "macos")))]
const HASH: &str = "";

pub fn public_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() > 4096
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let (host, tail) = raw.strip_prefix("https://")?.split_once('/')?;
    let tail = tail.split('#').next()?;
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let path = path.trim_end_matches('/');
    let id = match host.to_ascii_lowercase().as_str() {
        "youtube.com" | "www.youtube.com" | "m.youtube.com" => match path {
            "watch" => {
                let mut ids = query.split('&').filter_map(|s| s.strip_prefix("v="));
                let id = ids.next()?;
                if ids.next().is_some() {
                    return None;
                }
                id
            }
            _ => path
                .strip_prefix("shorts/")
                .or_else(|| path.strip_prefix("embed/"))?,
        },
        "youtu.be" => path,
        "vimeo.com" | "www.vimeo.com" | "player.vimeo.com" => {
            let n = path.strip_prefix("video/").unwrap_or(path);
            return ((1..=15).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| format!("https://vimeo.com/{n}"));
        }
        _ => return None,
    };
    (id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
    .then(|| format!("https://www.youtube.com/watch?v={id}"))
}

pub struct Query {
    pub link: String,
    pub from: String,
    pub to: String,
    pub mode: i32,
}
pub struct Reply {
    pub link: String,
    pub label: String,
    pub voice: Option<VoiceSource>,
    pub subtitles: Option<Track>,
    pub cached: bool,
    pub partial: bool,
}
fn mismatch() -> &'static str {
    tr(
        "Длительность перевода не совпадает с видео.",
        "Translation duration does not match the video.",
    )
}
pub(super) fn storage() -> &'static str {
    tr(
        "Проверьте доступ к кэшу Frame.",
        "Check access to the Frame cache.",
    )
}
fn missing() -> &'static str {
    tr(
        "Установите проверенный vot-cli 2.2.0 по инструкции Frame.",
        "Install verified vot-cli 2.2.0 as described in the Frame guide.",
    )
}
pub(super) fn cancelled() -> &'static str {
    tr("Перевод отменён.", "Translation cancelled.")
}
pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").unwrap();
    }
    out
}
fn verify(base: &Path, token: &Token) -> Result<PathBuf> {
    let exe = base.join(if cfg!(windows) {
        "vot-cli-2.2.0.exe"
    } else {
        "vot-cli-2.2.0"
    });
    if !exe
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 110_000_000)
        || exe.canonicalize().ok().as_ref() != Some(&exe)
    {
        return Err(missing());
    }
    let mut f = fs::File::open(&exe).map_err(|_| missing())?;
    let mut buf = [0; 65536];
    let mut hash = Sha256::new();
    loop {
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let n = f.read(&mut buf).map_err(|_| missing())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if hex(&hash.finalize()) != HASH {
        return Err(missing());
    }
    Ok(exe)
}
pub(super) fn directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(windows)]
    fs::create_dir(dir)
}
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if local_video_library::volume::local_directory(&self.0)
            .as_ref()
            .ok()
            == Some(&self.0)
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

const BRIDGE_HASH: &str = "f52933c0c0facb5b7852008bc52ebbf72c4e45f0b86cbcece4b7c5c0eccf31e9";
fn bridge(base: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let bad = || {
        tr(
            "Для Диска нужны Deno и модуль Frame VOT. См. инструкцию Frame.",
            "Disk needs Deno and the Frame VOT helper. See the Frame guide.",
        )
    };
    let path = base.join("frame-vot-3.3.1.mjs");
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() < 256 * 1024)
        || path.canonicalize().ok().as_ref() != Some(&path)
    {
        return Err(bad());
    }
    let code = fs::read(path).map_err(|_| bad())?;
    if hex(&Sha256::digest(&code)) != BRIDGE_HASH {
        return Err(bad());
    }
    let exe = crate::library::download::vot_runtime(base).ok_or_else(bad)?;
    Ok((exe, code))
}

fn download(
    exe: &Path,
    dir: &Path,
    q: &Query,
    subs: bool,
    token: &Token,
    preview: bool,
) -> Result<bool> {
    if token.load(Ordering::Acquire) {
        return Err(cancelled());
    }
    let mut cmd = Command::new(exe);
    let private = disk::disk_link(&q.link);
    // The isolated helper never receives a token or a local video path.
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", "")
        .env("HOME", dir)
        .env("TMPDIR", dir)
        .env("TEMP", dir)
        .env("TMP", dir)
        .stdin(if private {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
    }
    if private {
        let mode = if subs {
            "subs"
        } else if preview {
            "preview"
        } else {
            "voice"
        };
        let network = "--allow-net=api.browser.yandex.ru:443,*.yandex.net:443,*.yandexcloud.net:443,*.yandex.ru:443";
        cmd.env("DENO_DIR", dir.join("deno"))
            .env("DENO_NO_UPDATE_CHECK", "1")
            .args([
                "run",
                "--no-config",
                "--no-lock",
                "--no-npm",
                "--cached-only",
                "--no-prompt",
                network,
                "--allow-write=track.mp3,track.srt",
                "client.mjs",
                &q.from,
                &q.to,
                mode,
            ]);
    } else {
        // Only canonical public URLs can reach argv, even on a malformed reply.
        if public_url(&q.link).as_ref() != Some(&q.link) {
            return Err(missing());
        }
        cmd.args(["--no-visual", "--no-title", "--outfile=track"])
            .arg(format!("--lang={}", q.from))
            .arg(format!("--reslang={}", q.to));
        if subs {
            cmd.args(["--subs", "--subs-format=srt"]);
        }
        cmd.arg(&q.link);
    }
    let mut child = cmd.spawn().map_err(|_| missing())?;
    if private
        && child
            .stdin
            .take()
            .is_none_or(|mut pipe| pipe.write_all(q.link.as_bytes()).is_err())
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(missing());
    }
    let started = Instant::now();
    let (file, max) = if subs {
        ("track.srt", 2 * 1024 * 1024)
    } else {
        ("track.mp3", 384 * 1024 * 1024)
    };
    let output = dir.join(file);
    loop {
        let cancel = token.load(Ordering::Acquire);
        let timed_out = started.elapsed() > Duration::from_secs(if subs { 90 } else { 900 });
        let too_big = output
            .symlink_metadata()
            .is_ok_and(|m| !m.is_file() || m.len() > max);
        if !cancel && !timed_out && !too_big {
            match child.try_wait() {
                Ok(Some(s)) => return Ok(s.success()),
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(80));
                    continue;
                }
                Err(_) => {}
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        if cancel {
            return Err(cancelled());
        }
        return Ok(false);
    }
}

impl Query {
    #[cfg(test)]
    pub(super) fn run(
        self,
        base: &Path,
        duration: i64,
        token: &Token,
        local: Option<disk::Submission>,
        progress: impl Fn(&'static str),
    ) -> Result<Reply> {
        self.run_for(base, duration, token, local, "", progress)
    }
    pub(super) fn run_for(
        mut self,
        base: &Path,
        duration: i64,
        token: &Token,
        local: Option<disk::Submission>,
        owner: &str,
        progress: impl Fn(&'static str),
    ) -> Result<Reply> {
        if duration > 14_400_000 {
            return Err(tr(
                "VOT поддерживает видео до 4 часов.",
                "VOT supports videos up to 4 hours.",
            ));
        }
        let cache_id = if let Some(source) = &local {
            self.link.clear();
            source.cache_id(duration)?
        } else {
            self.link = public_url(&self.link).ok_or_else(|| {
                tr(
                    "Нужна публичная HTTPS-ссылка YouTube или Vimeo.",
                    "Provide a public YouTube or Vimeo HTTPS link.",
                )
            })?;
            self.link.clone()
        };
        if !["en", "ru", "es", "fr", "de", "it", "zh", "ja", "ko", "ar"]
            .contains(&self.from.as_str())
            || !["ru", "en", "kk"].contains(&self.to.as_str())
            || self.from == self.to
            || !(0..=2).contains(&self.mode)
        {
            return Err(tr(
                "Проверьте языки перевода.",
                "Check the translation languages.",
            ));
        }
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let cache = Cache::open(base)?;
        let dir = &cache.dir;
        let key = hex(&Sha256::digest(format!(
            "{}:{}:{}",
            cache_id, self.from, self.to
        )));
        let key = cache.scoped(owner, &key)?;
        let audio = dir.join(format!("{key}.mp3"));
        let text = dir.join(format!("{key}.srt"));
        let label = format!("VOT · {}", self.to.to_uppercase());
        let read_text = |p: &Path| subtitles::read_timed_file(p, label.clone()).ok();
        let want_voice = self.mode != 2;
        let want_subs = self.mode != 1;
        let mut voice = want_voice.then(|| VoiceSource::read(&audio).ok()).flatten();
        let mut subtitles = want_subs.then(|| read_text(&text)).flatten();
        let cached = (!want_voice || voice.is_some()) && (!want_subs || subtitles.is_some());
        // An existing track remains usable if the optional helper was removed.
        let offline = local.as_ref().is_some_and(|s| s.auth.is_empty());
        if let Some(submission) = local.as_ref().filter(|_| !offline) {
            disk::retry(&submission.auth, dir, token)?;
        }
        if offline && voice.is_none() && subtitles.is_none() {
            return Err(disk::no_token());
        }
        let cli = if cached || offline {
            None
        } else {
            match if local.is_some() {
                bridge(base)
            } else {
                verify(base, token).map(|p| (p, Vec::new()))
            } {
                Ok(exe) => Some(exe),
                Err(_) if voice.is_some() || subtitles.is_some() => None,
                Err(msg) => return Err(msg),
            }
        };
        if let Some((exe, code)) = cli {
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let temp = dir.join(format!("tmp-{}-{stamp}", std::process::id()));
            directory(&temp).map_err(|_| storage())?;
            let scratch = Scratch(temp);
            if !code.is_empty() {
                fs::File::create_new(scratch.0.join("client.mjs"))
                    .and_then(|mut f| f.write_all(&code))
                    .map_err(|_| storage())?;
            }
            let mut fetch = |query: &Query| -> Result<()> {
                let needs_processing = local.is_some() && (!want_voice || voice.is_some());
                if (want_voice && voice.is_none()) || needs_processing {
                    progress(if needs_processing {
                        tr("VOT · Распознаём речь…", "VOT · Recognizing speech…")
                    } else {
                        tr("VOT · Ждём озвучку…", "VOT · Waiting for voice-over…")
                    });
                    let file = scratch.0.join("track.mp3");
                    if download(&exe, &scratch.0, query, false, token, needs_processing)?
                        && !needs_processing
                        && let Ok(track) = VoiceSource::read(&file)
                    {
                        if duration > 0
                            && track
                                .duration_ms
                                .is_some_and(|n| n.abs_diff(duration) > 2000)
                        {
                            return Err(mismatch());
                        }
                        fs::rename(&file, &audio).map_err(|_| storage())?;
                        voice = VoiceSource::read(&audio).ok();
                    }
                }
                if subtitles.is_none() && want_subs {
                    progress(tr("VOT · Получаем субтитры…", "VOT · Fetching subtitles…"));
                    let file = scratch.0.join("track.srt");
                    if download(&exe, &scratch.0, query, true, token, false)?
                        && let Some(track) = read_text(&file)
                    {
                        if duration > 0 && track.cues.iter().any(|c| c.end > duration + 2000) {
                            return Err(mismatch());
                        }
                        fs::rename(&file, &text).map_err(|_| storage())?;
                        subtitles = Some(track);
                    }
                }
                Ok(())
            };
            if let Some(source) = &local {
                source.share(&scratch.0, duration, token, &progress, |link| {
                    let temporary = Query {
                        link,
                        from: self.from.clone(),
                        to: self.to.clone(),
                        mode: self.mode,
                    };
                    fetch(&temporary)
                })?;
            } else {
                fetch(&self)?;
            }
        }
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if voice.is_none() && subtitles.is_none() {
            if local.is_some() {
                return Err(tr(
                    "VOT не вернул перевод. Проверьте язык или попробуйте позже.",
                    "VOT did not return a translation. Check the language or retry later.",
                ));
            }
            return Err(tr(
                "VOT не вернул дорожки. Проверьте ссылку, язык и сеть.",
                "VOT returned no tracks. Check the link, language and network.",
            ));
        }
        if duration > 0
            && (voice
                .as_ref()
                .and_then(|v| v.duration_ms)
                .is_some_and(|ms| ms.abs_diff(duration) > 2000)
                || subtitles
                    .as_ref()
                    .is_some_and(|s| s.cues.iter().any(|c| c.end > duration + 2000)))
        {
            return Err(mismatch());
        }
        cache.hit(&key, voice.is_some(), subtitles.is_some())?;
        cache.sweep(&key)?;
        // A valid cached track must not be delivered for a source replaced
        // while the cache was being read or VOT was processing the request.
        if let Some(submission) = &local {
            submission.cache_id(duration)?;
        }
        let partial = want_voice && voice.is_none() || want_subs && subtitles.is_none();
        Ok(Reply {
            link: self.link,
            label,
            voice,
            subtitles,
            cached: cached || offline,
            partial,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Temp;
    use local_video_library::db::Db;
    const VIDEO: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
    fn request(mode: i32) -> Query {
        Query {
            link: VIDEO.into(),
            from: "en".into(),
            to: "ru".into(),
            mode,
        }
    }
    #[test]
    fn vot_canonical_links_never_pass_private_query_data() {
        for value in [
            "https://youtu.be/jNQXAC9IVRw?si=secret",
            "https://youtube.com/shorts/jNQXAC9IVRw#app",
            "https://m.youtube.com/watch?other=secret&v=jNQXAC9IVRw&list=test",
        ] {
            assert_eq!(public_url(value).as_deref(), Some(VIDEO));
        }
        assert_eq!(
            public_url("https://player.vimeo.com/video/123?token=drop").as_deref(),
            Some("https://vimeo.com/123")
        );
        for value in [
            "file:///tmp/private.mp4",
            "https://127.0.0.1/test",
            "http://youtu.be/jNQXAC9IVRw",
            "https://youtu.be@bad.site/jNQXAC9IVRw",
            "https://www.youtube.com/watch?v=short",
            "https://youtu.be/jNQXAC9IVRw/secret",
            "https://vimeo.com/12/private",
            "https://youtube.com/watch?v=jNQXAC9IVRw&v=jNQXAC9IVRw",
            "--cookies-from-browser=chrome",
        ] {
            assert_eq!(public_url(value), None);
        }
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = db.upsert_scanned_file("film.mp4", 8128, 1).unwrap();
        db.remember_video_source(id, VIDEO).unwrap();
        assert_eq!(db.video_source(id).unwrap().as_deref(), Some(VIDEO));
        db.upsert_scanned_file("film.mp4", 8128, 2).unwrap();
        assert!(db.video_source(id).unwrap().is_none());
    }
    #[test]
    fn vot_remove_one_video_and_kind_including_legacy_tracks() {
        use crate::translation::{cache, remove_cached};
        let d = Temp::new();
        let db = Db::open(Path::new(":memory:")).unwrap();
        let id = db.upsert_scanned_file("film.mp4", 8128, 1).unwrap();
        let card = db.video_card(id).unwrap().unwrap();
        let root = local_video_library::volume::save_root(d.path()).unwrap();
        let owner = cache::owner(&root, id);
        let other = cache::owner(&root, id + 1);
        let c = Cache::open(d.path()).unwrap();
        let key = hex(&Sha256::digest(format!("{VIDEO}:en:ru")));
        let text = c.dir.join(format!("{key}.srt"));
        fs::write(&text, "1\n00:00:04,500 --> 00:00:06,200\nТест\n").unwrap();
        drop(c);
        assert!(
            request(2)
                .run_for(
                    d.path(),
                    19000,
                    &Token::default(),
                    None,
                    &owner,
                    |_| panic!()
                )
                .unwrap()
                .cached
        );
        let c = Cache::open(d.path()).unwrap();
        let migrated = c.dir.join(format!("{owner}{}.srt", &key[..32]));
        let dub = c.dir.join(format!("{owner}{}.mp3", &key[..32]));
        let keep = c.dir.join(format!("{other}{}.mp3", &key[..32]));
        let legacy = c.dir.join(format!(
            "{}.mp3",
            hex(&Sha256::digest(format!("{VIDEO}:fr:ru")))
        ));
        for f in [&dub, &keep, &legacy] {
            fs::write(f, "test").unwrap();
        }
        assert!(!text.exists() && migrated.exists());
        assert!(c.snapshot(cache::now()).unwrap());
        drop(c);
        assert_eq!(
            remove_cached(d.path(), &root, &card, Some(VIDEO.into()), true, false),
            Ok(2)
        );
        assert!(migrated.exists() && keep.exists() && !legacy.exists() && !dub.exists());
        fs::remove_file(&keep).unwrap();
        let c = Cache::open(d.path()).unwrap();
        assert_eq!(c.restore().unwrap(), 1);
        assert!(migrated.exists() && keep.exists() && !legacy.exists() && !dub.exists());
    }
    #[test]
    fn vot_cached_srt_is_offline_bounded_and_cancelable() {
        let d = Temp::new();
        let token = Token::default();
        let cache = d.path().join("vot-cache");
        directory(&cache).unwrap();
        let key = hex(&Sha256::digest(format!("{VIDEO}:en:ru")));
        let file = cache.join(format!("{key}.srt"));
        fs::write(&file, "1\n00:00:04,500 --> 00:00:06,200\n<i>Тест</i>\n").unwrap();
        let offline = |_: &str| panic!("unexpected network call");
        let reply = request(2)
            .run(d.path(), 19000, &token, None, offline)
            .unwrap();
        assert!(reply.cached && !reply.partial && reply.voice.is_none());
        let cue = &reply.subtitles.unwrap().cues[0];
        assert_eq!(
            (cue.start, cue.end, cue.text.as_str()),
            (4500, 6200, "Тест")
        );
        let partial = request(0)
            .run(d.path(), 19000, &token, None, offline)
            .unwrap();
        assert!(partial.partial && partial.subtitles.is_some() && partial.voice.is_none());
        assert!(
            request(2)
                .run(d.path(), 1000, &token, None, offline)
                .is_err()
        );
        assert!(
            request(2)
                .run(d.path(), 14_400_001, &token, None, offline)
                .is_err()
        );
        let mut bad = request(2);
        bad.from = "en --proxy=x".into();
        assert!(bad.run(d.path(), 19000, &token, None, offline).is_err());
        fs::write(
            d.path().join(if cfg!(windows) {
                "vot-cli-2.2.0.exe"
            } else {
                "vot-cli-2.2.0"
            }),
            b"invalid",
        )
        .unwrap();
        assert!(verify(d.path(), &token).is_err());
        token.store(true, Ordering::Release);
        assert!(
            request(2)
                .run(d.path(), 19000, &token, None, offline)
                .is_err()
        );
    }
    #[test]
    fn vot_voice_rejects_non_audio_and_links() {
        let d = Temp::new();
        let p = d.path().join("track.mp3");
        fs::write(&p, [0; 140]).unwrap();
        assert!(VoiceSource::read(&p).is_err());
        let mut h = [0; 200];
        h[..4].copy_from_slice(&[0xff, 0xf3, 0xc4, 0xc0]);
        h[13..17].copy_from_slice(b"Info");
        h[20] = 1;
        h[21..25].copy_from_slice(&795u32.to_be_bytes());
        fs::write(&p, h).unwrap();
        assert_eq!(VoiceSource::read(&p).unwrap().duration_ms, Some(19080));
        fs::hard_link(&p, d.path().join("second.mp3")).unwrap();
        assert!(VoiceSource::read(&p).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn vot_disk_link_is_only_passed_on_stdin() {
        use std::os::unix::fs::PermissionsExt;
        let temp = Temp::new();
        let executable = temp.path().join("observe");
        fs::write(
            &executable,
            r#"#!/bin/sh
printf '%s' "$@" > argv
/usr/bin/env > environment
/bin/cat > input
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut q = request(1);
        q.link = "https://disk.yandex.ru/i/temporary_share".into();
        assert!(
            download(
                &executable,
                temp.path(),
                &q,
                false,
                &Token::default(),
                false
            )
            .unwrap()
        );
        for name in ["argv", "environment"] {
            assert!(
                !fs::read_to_string(temp.path().join(name))
                    .unwrap()
                    .contains("temporary_share")
            );
        }
        assert_eq!(
            fs::read_to_string(temp.path().join("input")).unwrap(),
            q.link
        );
        q.link.push_str("?wrong");
        assert!(
            download(
                &executable,
                temp.path(),
                &q,
                false,
                &Token::default(),
                false
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn vot_cancellation_stops_a_stalled_process() {
        use std::os::unix::fs::PermissionsExt;
        let temp = Temp::new();
        let executable = temp.path().join("wait");
        fs::write(&executable, "#!/bin/sh\nexec /bin/sleep 15\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let token = Token::default();
        let flag = token.clone();
        let start = Instant::now();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(130));
                flag.store(true, Ordering::Release);
            });
            assert_eq!(
                download(&executable, temp.path(), &request(1), false, &token, false),
                Err(cancelled())
            );
        });
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    // Only invoked explicitly, with a pinned CLI and a fixed public speech clip.
    #[test]
    fn vot_explicit_public_smoke_and_cache() {
        let Some(cli) = std::env::var_os("LVL_TEST_VOT_CLI") else {
            return;
        };
        let d = Temp::new();
        let exe = d.path().join(if cfg!(windows) {
            "vot-cli-2.2.0.exe"
        } else {
            "vot-cli-2.2.0"
        });
        fs::copy(cli, &exe).unwrap();
        let token = Token::default();
        let reply = request(0)
            .run(d.path(), 19000, &token, None, |subs| {
                eprintln!("VOT request, subs={subs}")
            })
            .unwrap();
        assert!(!reply.cached && !reply.partial);
        let voice = reply.voice.unwrap();
        let subs = reply.subtitles.unwrap();
        eprintln!(
            "VOT returned {:?}ms, {} cues",
            voice.duration_ms,
            subs.cues.len()
        );
        assert!(voice.duration_ms.is_some_and(|ms| ms.abs_diff(19000) < 200));
        assert!(subs.cues.len() >= 2);
        fs::rename(&exe, d.path().join("disabled")).unwrap();
        let offline = |_: &str| panic!("retried while offline");
        for mode in [0, 1, 2] {
            let reply = request(mode)
                .run(d.path(), 19000, &token, None, offline)
                .unwrap();
            assert!(reply.cached && !reply.partial);
            assert_eq!(reply.voice.is_some(), mode != 2);
            assert_eq!(reply.subtitles.is_some(), mode != 1);
        }
        assert!(
            request(0)
                .run(d.path(), 60_000, &token, None, offline)
                .is_err()
        );
    }
}
