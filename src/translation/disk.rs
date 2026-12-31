//! An explicit, per-video operation. Disk sees a randomly named black MP4
//! with one audio stream. The temporary public URL never becomes a video source.
mod http;
use self::http::{Disk, Request, Transport};
use super::{Result, Token, vot::cancelled};
use local_video_library::{
    db::SavedLibraryRoot,
    locale::tr,
    player,
    scanner::{files::audio::AudioExport, media_tools::MediaTools},
    volume::{self, VolumeStatus},
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    thread,
    time::Duration,
};

pub(super) fn valid_token(auth: &str) -> bool {
    http::valid_token(auth)
}
pub(super) fn invalid_token() -> &'static str {
    tr(
        "Токен Диска недействителен или не даёт доступа к папке приложения. Введите новый.",
        "Invalid Disk token or no app folder access. Enter a new token.",
    )
}
pub(super) fn authorize(auth: &str, token: &Token) -> Result<()> {
    if !valid_token(auth) {
        return Err(invalid_token());
    }
    let api = Disk { auth, token };
    let (200, body) = api.send(&"0".repeat(32), Request::Folder)? else {
        return Err(unavailable());
    };
    binding(&body).map(|_| ())
}
fn upload_digest(path: &Path, token: &Token) -> Result<String> {
    let mut file = fs::File::open(path).map_err(|_| storage())?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let n = file.read(&mut buf).map_err(|_| storage())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(super::vot::hex(&hash.finalize()))
}

fn unavailable() -> &'static str {
    tr(
        "Яндекс Диск недоступен. Проверьте сеть и доступ.",
        "Yandex Disk unavailable. Check network and permissions.",
    )
}
pub(super) fn invalid() -> &'static str {
    tr(
        "Видео изменилось или дорожка недоступна. Откройте видео заново.",
        "Video changed or track unavailable. Reopen the video.",
    )
}
pub(super) fn cleanup_error() -> &'static str {
    tr(
        "Очистка Диска не подтверждена. Повторите с исходным аккаунтом и приложением.",
        "Disk cleanup unconfirmed. Retry with the original account and app.",
    )
}
fn manual_cleanup_error() -> &'static str {
    tr(
        "Не удалось подтвердить объект на Диске. Проверьте копию вручную по инструкции Frame.",
        "Disk object not verified. Check the copy manually as described in the Frame guide.",
    )
}
pub(super) fn cleanup_notice(error: Option<&'static str>) -> Option<&'static str> {
    error.filter(|message| *message == cleanup_error() || *message == manual_cleanup_error())
}
fn storage() -> &'static str {
    tr(
        "Недоступна папка кэша Frame.",
        "Frame cache folder unavailable.",
    )
}
pub(super) fn no_token() -> &'static str {
    tr(
        "Перевода в кэше нет. Введите OAuth-токен Диска с доступом к папке приложения.",
        "No cached translation. Enter a Disk OAuth token with app folder access.",
    )
}

pub(super) fn selected_path(
    root: &Path,
    relative: &str,
    identity: &player::FileIdentity,
) -> Result<PathBuf> {
    let file = player::resolve_video(root, relative).map_err(|_| invalid())?;
    if !identity.matches(&file).map_err(|_| invalid())? {
        return Err(invalid());
    }
    Ok(file)
}

#[derive(Clone)]
pub(crate) struct Source {
    root: PathBuf,
    relative: String,
    identity: player::FileIdentity,
    pub tracks: Vec<String>,
}
impl Source {
    pub fn inspect(
        root: Option<&SavedLibraryRoot>,
        relative: &str,
        selected: Option<&player::FileIdentity>,
        token: &Token,
    ) -> Option<Self> {
        let selected = selected?;
        let VolumeStatus::Available(path) = volume::resolve_root_path(root?) else {
            return None;
        };
        Self::open(
            path,
            relative,
            selected,
            &MediaTools::installed().ok()?,
            token,
        )
    }
    fn open(
        root: PathBuf,
        relative: &str,
        identity: &player::FileIdentity,
        tools: &MediaTools,
        token: &Token,
    ) -> Option<Self> {
        let path = selected_path(&root, relative, identity).ok()?;
        let tracks = tools
            .vot_audio_tracks(&path, &|| token.load(Ordering::Acquire))
            .ok()?;
        let current = selected_path(&root, relative, identity).ok()?;
        if tracks.is_empty() || current != path {
            return None;
        }
        Some(Self {
            root,
            relative: relative.to_owned(),
            identity: identity.clone(),
            tracks: tracks.into_iter().map(|t| t.label).collect(),
        })
    }
    pub(super) fn export(&self, options: &AudioExport, token: &Token) -> Result<String> {
        self.path()?;
        if options.track >= self.tracks.len() {
            return Err(invalid());
        }
        let tools = MediaTools::installed().map_err(|_| invalid())?;
        local_video_library::scanner::files::audio::export_audio(
            &tools,
            &self.root,
            &self.relative,
            options,
            &|| token.load(Ordering::Acquire),
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                return tr(
                    "Выберите доступную для записи папку в текущей медиатеке.",
                    "Choose a writable folder in the current library.",
                );
            }
            tr(
                "Не удалось сохранить звук. Проверьте дорожку, место и доступ к папке.",
                "Could not save audio. Check the track, free space and folder permissions.",
            )
        })
    }
    fn path(&self) -> Result<PathBuf> {
        selected_path(&self.root, &self.relative, &self.identity)
    }
}

pub(super) fn local_key(path: &Path, identity: &player::FileIdentity, track: usize) -> String {
    let mut h = Sha256::new();
    let path = path.as_os_str().as_encoded_bytes();
    h.update((path.len() as u64).to_le_bytes());
    h.update(path);
    h.update(identity.cache_key().as_bytes());
    h.update((track as u64).to_le_bytes());
    // Never reuse a translation indexed only by path, size and mtime.
    format!("disk:v2:{}", super::vot::hex(&h.finalize()))
}

pub(super) struct Submission {
    pub source: Source,
    pub track: usize,
    pub auth: String,
}
impl Submission {
    pub fn cache_id(&self, duration: i64) -> Result<String> {
        if self.track >= self.source.tracks.len() || !(1..=14_400_000).contains(&duration) {
            return Err(invalid());
        }
        let path = self.source.path()?;
        Ok(local_key(&path, &self.source.identity, self.track))
    }
    pub fn share(
        &self,
        dir: &Path,
        duration: i64,
        token: &Token,
        progress: &impl Fn(&'static str),
        translate: impl FnOnce(String) -> Result<()>,
    ) -> Result<()> {
        let api = Disk {
            auth: &self.auth,
            token,
        };
        let cache = dir.parent().ok_or_else(storage)?;

        progress(tr(
            "Готовим чёрный кадр и выбранную дорожку…",
            "Preparing black video and the selected audio track…",
        ));
        let file = dir.join("audio.mp4");
        let path = self.source.path()?;
        MediaTools::installed()
            .map_err(|_| storage())?
            .vot_copy(&path, self.track, duration, &file, &|| {
                token.load(Ordering::Acquire)
            })
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::FileTooLarge {
                    tr(
                        "Дорожка превышает лимит 512 МиБ.",
                        "Audio exceeds the 512 MiB limit.",
                    )
                } else {
                    tr(
                        "Не удалось подготовить звук для MP4. Выберите другую дорожку.",
                        "Cannot prepare MP4 audio. Select another track.",
                    )
                }
            })?;
        self.source.path()?;
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        progress(tr(
            "Отправляем звук на Яндекс Диск…",
            "Uploading audio to Yandex Disk…",
        ));
        with_share(
            &api,
            cache,
            (&file, Some(upload_digest(&file, token)?)),
            token,
            progress,
            || self.source.path().map(|_| ()),
            |url| {
                // Do not leave the upload in the translation helper's working directory.
                fs::remove_file(&file).map_err(|_| storage())?;
                translate(url)
            },
        )
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(super) fn disk_link(s: &str) -> bool {
    let Some((host, tail)) = s.strip_prefix("https://").and_then(|u| u.split_once('/')) else {
        return false;
    };
    let Some((kind, id)) = tail.split_once('/') else {
        return false;
    };
    matches!(host, "disk.yandex.ru" | "disk.yandex.com" | "yadi.sk")
        && matches!(kind, "i" | "d")
        && (6..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn json(body: &str, key: &str) -> Option<String> {
    Connection::open_in_memory()
        .ok()?
        .query_row("SELECT json_extract(?1,?2)", [body, key], |r| r.get(0))
        .ok()
}
// A resource ID is scoped to its owner. All requests also use app:/, so
// switching OAuth clients cannot redirect a recovery job to another folder.
// Never persist the owner, credentials, share URL or the source path.
fn binding(body: &str) -> Result<String> {
    let resource = json(body, "$.resource_id")
        .filter(|s| !s.is_empty() && s.len() <= 1024)
        .ok_or_else(cleanup_error)?;
    Ok(super::vot::hex(&Sha256::digest(resource.as_bytes())))
}
fn cleanup_reason(error: &'static str) -> &'static str {
    if error == invalid_token() {
        error
    } else {
        cleanup_error()
    }
}
fn scope(api: &impl Transport, id: &str) -> Result<String> {
    let (200, body) = api.send(id, Request::Folder).map_err(cleanup_reason)? else {
        return Err(cleanup_error());
    };
    binding(&body)
}

fn hash_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_scope(api: &impl Transport, id: &str, folder: &str) -> Result<()> {
    if scope(api, id)? != folder {
        return Err(cleanup_error());
    }
    Ok(())
}

fn sharing(body: &str) -> Result<bool> {
    // A non-null public field, even of an unexpected type, is not proof
    // of revocation. Never mistake a JSON extraction/type error for absence.
    Connection::open_in_memory()
        .and_then(|db| {
            db.query_row(
                "SELECT coalesce(json_type(?1,'$.public_url') <> 'null',0)
                     OR coalesce(json_type(?1,'$.public_key') <> 'null',0)",
                [body],
                |r| r.get(0),
            )
        })
        .map_err(|_| cleanup_error())
}

// None = absent, only meaningful in the original app folder. An object ID
// is mandatory: a positive lookup of a random name does not authorize removal.
fn inspect(api: &impl Transport, id: &str, folder: &str, expected: &str) -> Result<Option<bool>> {
    check_scope(api, id, folder)?;
    let (code, body) = api.send(id, Request::Inspect).map_err(cleanup_reason)?;
    if code == 404 {
        return Ok(None);
    }
    if code != 200 {
        return Err(cleanup_error());
    }
    if binding(&body)? != expected {
        return Err(cleanup_error());
    }
    Ok(Some(sharing(&body)?))
}

// Pending records are local evidence, not arbitrary writable files. Keep
// the same open descriptor during network operations and reject observable
// pathname, content or link-count changes before appending or unlinking.
// The final pathname check and unlink are not atomic against a local writer.
struct Marker {
    path: PathBuf,
    file: fs::File,
    identity: (u64, u64),
    text: String,
}

fn marker_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NOFOLLOW_ANY | O_NONBLOCK.
        options.custom_flags(0x20000000 | 0x4).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

fn marker_identity(file: &fs::File) -> Result<(u64, u64)> {
    let meta = file.metadata().map_err(|_| manual_cleanup_error())?;
    if !meta.is_file() || meta.len() > 229 {
        return Err(manual_cleanup_error());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(manual_cleanup_error());
        }
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // The output structure is valid for this live file handle.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || info.nNumberOfLinks != 1
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(manual_cleanup_error());
        }
        Ok((
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ))
    }
}

impl Marker {
    fn read(path: PathBuf) -> Result<Self> {
        if !path.symlink_metadata().is_ok_and(|m| m.is_file())
            || path.canonicalize().ok().as_ref() != Some(&path)
        {
            return Err(manual_cleanup_error());
        }
        let file = marker_options()
            .append(true)
            .open(&path)
            .map_err(|_| manual_cleanup_error())?;
        let identity = marker_identity(&file)?;
        let mut marker = Self {
            path,
            file,
            identity,
            text: String::new(),
        };
        marker.text = marker.read_checked()?;
        Ok(marker)
    }

    fn create(path: PathBuf, intent: &str) -> Result<Self> {
        let file = marker_options()
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| storage())?;
        let identity = marker_identity(&file)?;
        let mut marker = Self {
            path,
            file,
            identity,
            text: String::new(),
        };
        marker.append(intent)?;
        Ok(marker)
    }

    fn check_path(&self) -> Result<()> {
        if marker_identity(&self.file)? != self.identity
            || !self.path.symlink_metadata().is_ok_and(|m| m.is_file())
            || self.path.canonicalize().ok().as_ref() != Some(&self.path)
        {
            return Err(manual_cleanup_error());
        }
        let visible = marker_options()
            .open(&self.path)
            .map_err(|_| manual_cleanup_error())?;
        if marker_identity(&visible)? != self.identity {
            return Err(manual_cleanup_error());
        }
        Ok(())
    }

    fn read_checked(&mut self) -> Result<String> {
        self.check_path()?;
        self.file.rewind().map_err(|_| manual_cleanup_error())?;
        let mut text = String::new();
        (&mut self.file)
            .take(230)
            .read_to_string(&mut text)
            .map_err(|_| manual_cleanup_error())?;
        if text.len() > 229 {
            return Err(manual_cleanup_error());
        }
        self.check_path()?;
        Ok(text)
    }

    fn unchanged(&mut self) -> Result<()> {
        if self.read_checked()? != self.text {
            return Err(manual_cleanup_error());
        }
        Ok(())
    }

    fn append(&mut self, suffix: &str) -> Result<()> {
        self.unchanged()?;
        if self.text.len() + suffix.len() > 229 {
            return Err(manual_cleanup_error());
        }
        self.file
            .write_all(suffix.as_bytes())
            .and_then(|_| self.file.sync_all())
            .map_err(|_| manual_cleanup_error())?;
        self.text.push_str(suffix);
        self.unchanged()
    }

    fn remove(&mut self) -> Result<()> {
        self.unchanged()?;
        fs::remove_file(&self.path).map_err(|_| cleanup_error())
    }
}

fn cleanup(
    api: &impl Transport,
    marker: &mut Marker,
    id: &str,
    folder: &str,
    expected: &str,
    revoked: bool,
) -> Result<()> {
    // All operations address the app folder. Refuse a same-name replacement
    // and never accept a bare 404 as evidence that a share was revoked.
    let Some(shared) = inspect(api, id, folder, expected)? else {
        return if revoked {
            marker.remove()
        } else {
            Err(cleanup_error())
        };
    };
    if shared {
        let (200 | 201 | 202 | 204, _) =
            api.send(id, Request::Unpublish).map_err(cleanup_reason)?
        else {
            return Err(cleanup_error());
        };
        if inspect(api, id, folder, expected)? != Some(false) {
            return Err(cleanup_error());
        }
    }
    // Persist positive proof before trashing. An interrupted DELETE can
    // then be reconciled in the original app folder on the next attempt.
    if !revoked {
        marker.append("!")?;
    }
    // Re-check the verified object and its scope immediately before acting.
    if inspect(api, id, folder, expected)? != Some(false) {
        return Err(cleanup_error());
    }
    marker.unchanged()?;
    match api.send(id, Request::Trash).map_err(cleanup_reason)? {
        (204, _) => {}
        (202, _) if inspect(api, id, folder, expected)?.is_none() => {}
        _ => return Err(cleanup_error()),
    }
    marker.remove()
}

pub(super) fn pending(cache: &Path) -> bool {
    fs::read_dir(cache).map_or(true, |mut items| {
        items.any(|e| {
            e.map_or(true, |e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_prefix("pending-"))
                    .is_some_and(valid_id)
            })
        })
    })
}

pub(super) fn retry(auth: &str, cache: &Path, token: &Token) -> Result<()> {
    if !http::valid_token(auth) {
        return Err(invalid_token());
    }
    recover(&Disk { auth, token }, cache, token)
}

fn recover(api: &impl Transport, cache: &Path, token: &Token) -> Result<()> {
    let mut unresolved = false;
    let mut manual = false;
    for entry in fs::read_dir(cache).map_err(|_| storage())? {
        let entry = entry.map_err(|_| storage())?;
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix("pending-"))
            .filter(|s| valid_id(s))
        else {
            continue;
        };
        let Ok(mut marker) = Marker::read(entry.path()) else {
            // Includes an intent written before a PUT whose exact resource
            // ID never became known, or an interrupted write of that ID.
            manual = true;
            continue;
        };
        let text = marker.text.clone();
        let raw = text.strip_suffix('!').unwrap_or(&text);
        let Some((folder, hash)) = raw
            .strip_prefix(id)
            .and_then(|v| v.strip_prefix(':'))
            .and_then(|v| v.split_once(':'))
            .filter(|(folder, _)| hash_token(folder))
        else {
            // Legacy 32-character markers contain neither folder nor
            // resource binding. Keep them for manual review without API calls.
            manual = true;
            continue;
        };
        let recovered;
        let hash = if let Some((proof, bound)) = hash
            .strip_prefix('#')
            .and_then(|v| v.split_once(':'))
            .filter(|(h, _)| hash_token(h))
        {
            if bound.is_empty() && raw == text {
                // No link was published before binding. Trust neither a
                // filename nor a 404. Require the exact uploaded bytes.
                let confirm = || -> Result<String> {
                    check_scope(api, id, folder)?;
                    let (200, body) = api.send(id, Request::Inspect)? else {
                        return Err(cleanup_error());
                    };
                    if !json(&body, "$.sha256").is_some_and(|s| s.eq_ignore_ascii_case(proof))
                        || sharing(&body)?
                    {
                        return Err(manual_cleanup_error());
                    }
                    check_scope(api, id, folder)?;
                    binding(&body)
                };
                match confirm() {
                    Ok(identity) if marker.append(&identity).is_ok() => {
                        recovered = identity;
                        recovered.as_str()
                    }
                    Err(e) if e == invalid_token() => return Err(e),
                    Err(e) if e == manual_cleanup_error() => {
                        manual = true;
                        continue;
                    }
                    _ => {
                        unresolved = true;
                        continue;
                    }
                }
            } else {
                bound
            }
        } else {
            hash
        };
        if !hash_token(hash) {
            manual = true;
            continue;
        }
        match cleanup(api, &mut marker, id, folder, hash, raw != text) {
            Ok(()) => {}
            Err(error) if error == invalid_token() => return Err(error),
            Err(error) if error == manual_cleanup_error() => manual = true,
            Err(_) => unresolved = true,
        }
    }
    if manual {
        Err(manual_cleanup_error())
    } else if unresolved {
        Err(cleanup_error())
    } else {
        Ok(())
    }
}

fn with_share(
    api: &impl Transport,
    cache: &Path,
    upload_file: (&Path, Option<String>),
    token: &Token,
    progress: &impl Fn(&'static str),
    before_upload: impl FnOnce() -> Result<()>,
    translate: impl FnOnce(String) -> Result<()>,
) -> Result<()> {
    let (file, proof) = upload_file;
    let id: String = Connection::open_in_memory()
        .and_then(|db| db.query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0)))
        .map_err(|_| storage())?;
    let folder = scope(api, &id)?;
    let (200, body) = api.send(&id, Request::Link)? else {
        return Err(unavailable());
    };
    let upload = json(&body, "$.href").ok_or_else(unavailable)?;
    if token.load(Ordering::Acquire) {
        return Err(cancelled());
    }
    // Write the intent before PUT: a failed/cancelled request can still
    // create a remote object. Keep a content proof to reconcile an interrupted
    // PUT before the first receipt of a server-side resource ID.
    let proof = proof.map(|h| format!("#{h}:")).unwrap_or_default();
    let mut marker = Marker::create(
        cache.join(format!("pending-{id}")),
        &format!("{id}:{folder}:{proof}"),
    )?;
    #[cfg(unix)]
    fs::File::open(cache)
        .and_then(|f| f.sync_all())
        .map_err(|_| storage())?;
    let scope = check_scope(api, &id, &folder);
    if scope.is_err() || token.load(Ordering::Acquire) {
        // No PUT has started. Only this local intent may be removed.
        marker.remove()?;
        scope?;
        return Err(cancelled());
    }
    // The metadata probe and FFmpeg use a path, not the retained source
    // handle. Revalidate it after preparing the upload and again immediately
    // before transmission. This detects observable replacements, but is not
    // an atomic capability for FFmpeg's separate path open.
    let ready = before_upload();
    if ready.is_err() || token.load(Ordering::Acquire) {
        marker.remove()?;
        ready?;
        return Err(cancelled());
    }
    marker.unchanged()?;
    let Ok((201 | 202, _)) = api.send(&id, Request::Upload(&upload, file)) else {
        return Err(manual_cleanup_error());
    };
    // A confirmed upload is not yet a binding. Only append the exact object
    // hash after validating its metadata in the original folder. A torn
    // append cannot authorize publication or automatic removal.
    let mut prepare = || -> Result<String> {
        for _ in 0..15 {
            if token.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            match api.send(&id, Request::Metadata)? {
                (200, body) => {
                    let identity = binding(&body)?;
                    if sharing(&body)? {
                        return Err(cleanup_error());
                    }
                    check_scope(api, &id, &folder)?;
                    marker.append(&identity)?;
                    return Ok(identity);
                }
                (404, _) => thread::sleep(Duration::from_millis(400)),
                _ => break,
            }
        }
        Err(unavailable())
    };
    let identity = prepare().map_err(|e| {
        if e == invalid_token() {
            e
        } else {
            manual_cleanup_error()
        }
    })?;
    let result = (|| {
        if token.load(Ordering::Acquire) {
            return Err(cancelled());
        }
        if inspect(api, &id, &folder, &identity)? != Some(false) {
            return Err(cleanup_error());
        }
        marker.unchanged()?;
        let (200 | 201 | 202 | 204, _) = api.send(&id, Request::Publish)? else {
            return Err(unavailable());
        };
        for _ in 0..10 {
            if token.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            let (200, body) = api.send(&id, Request::Metadata)? else {
                return Err(unavailable());
            };
            if binding(&body)? != identity {
                return Err(cleanup_error());
            }
            if let Some(link) = json(&body, "$.public_url") {
                check_scope(api, &id, &folder)?;
                marker.unchanged()?;
                if !disk_link(&link) {
                    return Err(unavailable());
                }
                if token.load(Ordering::Acquire) {
                    return Err(cancelled());
                }
                return translate(link);
            }
            thread::sleep(Duration::from_millis(300));
        }
        Err(unavailable())
    })();
    progress(tr(
        "Закрываем ссылку и переносим копию в корзину Диска…",
        "Revoking the link and moving the copy to Disk trash…",
    ));
    cleanup(api, &mut marker, &id, &folder, &identity, false)?;
    result
}

#[cfg(test)]
mod tests;
