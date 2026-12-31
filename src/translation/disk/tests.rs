use super::*;
use crate::{
    common::Temp,
    translation::vot::{self, Query},
};
use std::{
    cell::{Cell, RefCell},
    process::Command,
};

type DiskHook = Box<dyn Fn(&str)>;

#[derive(Default)]
struct Mock {
    history: RefCell<Vec<&'static str>>,
    remote: RefCell<Option<String>>,
    disconnect: Cell<bool>,
    denied: Cell<bool>,
    invalid_link: bool,
    public: Cell<bool>,
    wrong_account: Cell<bool>,
    wrong_folder: Cell<bool>,
    missing: Cell<bool>,
    still_public: Cell<bool>,
    trash_failed: Cell<bool>,
    deny_publish: bool,
    intent_cache: Option<PathBuf>,
    lost_upload_reply: bool,
    cancel_upload: Option<Token>,
    invalid_binding: bool,
    upload_hash: Option<String>,
    change_folder_on_upload: bool,
    on_link: Option<Box<dyn Fn()>>,
    on_revoke: Option<DiskHook>,
    on_trash: Option<DiskHook>,
}
impl Transport for Mock {
    fn send(&self, id: &str, request: Request<'_>) -> Result<(u16, String)> {
        assert!(valid_id(id));
        assert_eq!(
            self.remote
                .borrow_mut()
                .get_or_insert_with(|| id.to_owned()),
            id
        );
        let mut steps = self.history.borrow_mut();
        if self.denied.get() {
            return Err(invalid_token());
        }
        if self.disconnect.get() {
            return Err(unavailable());
        }
        match request {
            Request::Folder => {
                let folder = if self.wrong_folder.get() {
                    "other:folder"
                } else {
                    "owner:folder"
                };
                Ok((200, format!(r#"{{"resource_id":"{folder}"}}"#)))
            }
            Request::Link => {
                steps.push("link");
                if let Some(hook) = &self.on_link {
                    hook();
                }
                Ok((
                    200,
                    r#"{"href":"https://uploader42o.disk.yandex.net/upload?id=2"}"#.into(),
                ))
            }
            Request::Upload(url, file) => {
                assert_eq!(url, "https://uploader42o.disk.yandex.net/upload?id=2");
                assert_eq!(file.file_name().unwrap(), "audio.mp4");
                steps.push("upload");
                if let Some(cache) = &self.intent_cache {
                    let marker = fs::read_to_string(cache.join(format!("pending-{id}"))).unwrap();
                    let folder = vot::hex(&Sha256::digest(b"owner:folder"));
                    assert_eq!(marker, format!("{id}:{folder}:"));
                }
                if self.change_folder_on_upload {
                    self.wrong_folder.set(true);
                }
                if let Some(token) = &self.cancel_upload {
                    token.store(true, Ordering::Release);
                }
                if self.lost_upload_reply {
                    // This mock accepts the upload but the caller never observes
                    // its HTTP response. Inspect still finds the remote object.
                    return Err(unavailable());
                }
                Ok((201, String::new()))
            }
            Request::Publish => {
                steps.push("publish");
                self.public.set(true);
                if self.deny_publish {
                    return Err(unavailable());
                }
                Ok((200, String::new()))
            }
            Request::Metadata | Request::Inspect => {
                if self.missing.get() {
                    return Ok((404, String::new()));
                }
                if self.wrong_account.get() {
                    return Ok((200, r#"{"resource_id":"other:123"}"#.into()));
                }
                if self.invalid_binding {
                    return Ok((200, r#"{"resource_id":""}"#.into()));
                }
                if !self.public.get() {
                    if let Some(hash) = &self.upload_hash {
                        return Ok((
                            200,
                            format!(r#"{{"resource_id":"owner:123","sha256":"{hash}"}}"#),
                        ));
                    }
                    return Ok((200, r#"{"resource_id":"owner:123"}"#.into()));
                }
                steps.push("meta");
                let link = if self.invalid_link {
                    "https://example.net/private.mp4"
                } else {
                    "https://disk.yandex.ru/i/abcDe_f3"
                };
                Ok((
                    200,
                    format!(r#"{{"resource_id":"owner:123","public_url":"{link}"}}"#),
                ))
            }
            Request::Unpublish => {
                steps.push("revoke");
                if !self.still_public.get() {
                    self.public.set(false);
                }
                if let Some(hook) = &self.on_revoke {
                    hook(id);
                }
                Ok((200, String::new()))
            }
            Request::Trash => {
                steps.push("trash");
                if self.trash_failed.get() {
                    return Ok((404, String::new()));
                }
                if let Some(hook) = &self.on_trash {
                    hook(id);
                }
                Ok((204, String::new()))
            }
        }
    }
}

#[test]
fn vot_disk_shares_only_a_verified_link_and_always_revokes() {
    for scenario in [
        "normal",
        "denied",
        "cancel",
        "vot failure",
        "invalid link",
        "offline",
    ] {
        let temp = Temp::new();
        let cache = temp.path();
        let api = Mock {
            deny_publish: scenario == "denied",
            invalid_link: scenario == "invalid link",
            ..Default::default()
        };
        let token = Token::default();
        let result = with_share(
            &api,
            cache,
            (&cache.join("audio.mp4"), None),
            &token,
            &|_| {},
            || Ok(()),
            |link| {
                assert!(!api.invalid_link && !api.deny_publish);
                assert_eq!(link, "https://disk.yandex.ru/i/abcDe_f3");
                api.history.borrow_mut().push("vot");
                if scenario == "offline" {
                    api.disconnect.set(true);
                }
                if scenario == "cancel" {
                    token.store(true, Ordering::Release);
                    return Err(cancelled());
                }
                if scenario == "vot failure" {
                    return Err(unavailable());
                }
                Ok(())
            },
        );
        assert_eq!(result.is_ok(), scenario == "normal");
        if scenario == "offline" {
            assert_eq!(result, Err(cleanup_error()));
            let marker = fs::read_dir(cache).unwrap().next().unwrap().unwrap().path();
            let data = fs::read_to_string(&marker).unwrap();
            assert!(data.starts_with(api.remote.borrow().as_ref().unwrap()));
            assert!(!data.contains("owner") && !data.contains("https"));
            api.disconnect.set(false);
            for flag in [
                &api.wrong_folder,
                &api.missing,
                &api.wrong_account,
                &api.still_public,
                &api.trash_failed,
            ] {
                flag.set(true);
                assert!(recover(&api, cache, &token).is_err());
                assert!(marker.exists());
                if !api.trash_failed.get() {
                    assert!(api.public.get());
                }
                flag.set(false);
            }
            // Lost DELETE reply. Only the original folder can now confirm absence.
            api.missing.set(true);
            api.wrong_folder.set(true);
            assert!(recover(&api, cache, &token).is_err() && marker.is_file());
            api.wrong_folder.set(false);
            recover(&api, cache, &token).unwrap();
        }
        assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
        let steps = api.history.borrow();
        assert!(steps.starts_with(&["link", "upload", "publish"]));
        assert!(steps.contains(&"revoke") && steps.last() == Some(&"trash"));
        assert_eq!(
            steps.contains(&"vot"),
            !api.deny_publish && !api.invalid_link
        );
    }
    for link in [
        "file:///tmp/test",
        "https://disk.yandex.ru/i/aabbcc?key=x",
        "https://disk.yandex.ru@localhost/i/aabbcc",
        "https://disk.yandex.ru/d/id/folder",
        "http://yadi.sk/i/aabbcc",
    ] {
        assert!(!disk_link(link));
    }
}

fn selected_source(dir: &Path, relative: &str, token: &Token) -> Source {
    let path = player::resolve_video(dir, relative).unwrap();
    let selected = player::FileIdentity::read(&path).unwrap();
    Source::open(dir.to_owned(), relative, &selected, &tools(), token).unwrap()
}

fn tools() -> MediaTools {
    std::env::var_os("LVL_TEST_TOOLS")
        .map(|dir| MediaTools::from_directory(Path::new(&dir)))
        .unwrap_or_else(|| MediaTools::installed().unwrap())
}

#[test]
fn vot_disk_prepares_only_selected_sound_and_black_frames() {
    let tools = tools();
    let temp = Temp::new();
    let src = temp.path().join("personal.mp4");
    let out = temp.path().join("audio.mp4");
    let bytes = include_bytes!("../../../tests/fixtures/tones.mp4");
    fs::write(&src, bytes).unwrap();
    let probe = |file: &Path, args: &[&str]| {
        let o = Command::new(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-of",
                "csv=p=0",
            ])
            .args(args)
            .arg(file)
            .output()
            .unwrap();
        assert!(o.status.success());
        String::from_utf8(o.stdout).unwrap()
    };
    let hashes = |file: &Path, select: &str| {
        let text = probe(
            file,
            &[
                "-select_streams",
                select,
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=data_hash",
            ],
        );
        text.split("SHA256:")
            .skip(1)
            .take(16)
            .map(|h| h[..64].to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(tools.vot_audio_tracks(&src, &|| false).unwrap().len(), 2);
    assert!(tools.vot_copy(&src, 0, 8000, &out, &|| true).is_err());
    assert!(!out.exists());
    tools.vot_copy(&src, 1, 8000, &out, &|| false).unwrap();
    let info = probe(&out, &["-show_entries", "stream=codec_type,width,height"]);
    assert_eq!(info.lines().count(), 2);
    assert!(info.contains("video,256,144") && info.contains("audio"));
    let selected = hashes(&out, "a:0");
    assert_eq!(selected.len(), 16);
    assert_eq!(selected, hashes(&src, "a:1"));
    assert_ne!(selected, hashes(&src, "a:0"));
    assert_ne!(hashes(&out, "v:0"), hashes(&src, "v:0"));
    assert!(tools.vot_copy(&src, 0, 8000, &out, &|| false).is_err());
    assert_eq!(fs::read(src).unwrap(), bytes);
}

#[test]
fn vot_disk_cache_is_offline_and_scoped_to_track_and_file() {
    let temp = Temp::new();
    let dir = temp.path();
    let src = dir.join("film.mp4");
    fs::write(&src, include_bytes!("../../../tests/fixtures/tones.mp4")).unwrap();
    let flag = Token::default();
    let source = selected_source(dir, "film.mp4", &flag);
    let request = |track| Submission {
        source: source.clone(),
        track,
        auth: String::new(),
    };
    let id = request(0).cache_id(8000).unwrap();
    assert_eq!(id, request(0).cache_id(8001).unwrap());
    assert_ne!(id, request(1).cache_id(8000).unwrap());
    assert!(request(2).cache_id(8000).is_err());
    let hash = vot::hex(&Sha256::digest(format!("{id}:en:ru")));
    let cache = dir.join("vot-cache");
    fs::create_dir(&cache).unwrap();
    fs::write(
        cache.join(format!("{hash}.srt")),
        "1\n00:00:00,000 --> 00:00:01,000\nПривет!\n",
    )
    .unwrap();
    let run = |track, mode| {
        Query {
            link: "".into(),
            from: "en".into(),
            to: "ru".into(),
            mode,
        }
        .run(dir, 8000, &flag, Some(request(track)), |_| {
            panic!("offline request")
        })
    };
    let response = run(0, 2).unwrap();
    assert!(response.link.is_empty() && response.cached && !response.partial);
    assert_eq!(response.subtitles.unwrap().cues[0].text, "Привет!");
    assert!(run(0, 0).unwrap().partial);
    assert_eq!(run(1, 2).err(), Some(no_token()));
    fs::write(&src, b"changed").unwrap();
    assert!(run(0, 2).is_err());
}

fn restore_mtime(path: &Path, time: std::time::SystemTime) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(time))
        .unwrap();
}

fn replace_same_mtime(path: &Path) {
    let original = path.metadata().unwrap();
    let replacement = path.with_file_name("replacement.mp4");
    fs::copy(path, &replacement).unwrap();
    restore_mtime(&replacement, original.modified().unwrap());
    // Windows can reject replacing an open file even with delete sharing.
    // Keep the selected object alive under a different name in this fixture.
    #[cfg(windows)]
    fs::rename(path, path.with_file_name("previous.mp4")).unwrap();
    fs::rename(replacement, path).unwrap();
    let current = path.metadata().unwrap();
    assert_eq!(current.len(), original.len());
    assert_eq!(current.modified().unwrap(), original.modified().unwrap());
}

#[test]
fn vot_disk_replaced_source_and_legacy_cache_never_match() {
    let temp = Temp::new();
    let dir = temp.path();
    let src = dir.join("film.mp4");
    fs::write(&src, include_bytes!("../../../tests/fixtures/tones.mp4")).unwrap();
    let token = Token::default();
    let source = selected_source(dir, "film.mp4", &token);
    let request = |source| Submission {
        source,
        track: 0,
        auth: String::new(),
    };
    let previous = request(source.clone());
    let current_id = previous.cache_id(8000).unwrap();
    assert!(current_id.starts_with("disk:v2:"));
    let run = |source| {
        Query {
            link: String::new(),
            from: "en".into(),
            to: "ru".into(),
            mode: 2,
        }
        .run(dir, 8000, &token, Some(request(source)), |_| {
            panic!("offline request")
        })
    };
    let cache = dir.join("vot-cache");
    vot::directory(&cache).unwrap();
    let old_meta = src.metadata().unwrap();
    let mut legacy = Sha256::new();
    legacy.update(src.canonicalize().unwrap().as_os_str().as_encoded_bytes());
    legacy.update(format!(
        ":{:?}:{}:0",
        old_meta.modified().unwrap(),
        old_meta.len()
    ));
    let old_id = format!("disk:{}", vot::hex(&legacy.finalize()));
    let stored = "1\n00:00:00,000 --> 00:00:01,000\nPrivate caption\n";
    let old_hash = vot::hex(&Sha256::digest(format!("{old_id}:en:ru")));
    fs::write(cache.join(format!("{old_hash}.srt")), stored).unwrap();
    assert_eq!(run(source.clone()).err(), Some(no_token()));
    let new_hash = vot::hex(&Sha256::digest(format!("{current_id}:en:ru")));
    fs::write(cache.join(format!("{new_hash}.srt")), stored).unwrap();
    assert!(run(source.clone()).unwrap().cached);
    replace_same_mtime(&src);
    assert_eq!(previous.cache_id(8000), Err(invalid()));
    assert_eq!(
        source.export(&AudioExport::default(), &token),
        Err(invalid())
    );
    assert_eq!(
        previous.share(&cache.join("scratch"), 8000, &token, &|_| {}, |_| panic!(
            "stale upload"
        )),
        Err(invalid())
    );
    let reopened = selected_source(dir, "film.mp4", &token);
    assert_ne!(
        request(reopened.clone()).cache_id(8000).unwrap(),
        current_id
    );
    assert_eq!(run(reopened).err(), Some(no_token()));
}

#[test]
fn vot_disk_rejects_replacement_before_opening_translation_dialog() {
    let temp = Temp::new();
    let dir = temp.path();
    let src = dir.join("film.mp4");
    fs::write(&src, include_bytes!("../../../tests/fixtures/tones.mp4")).unwrap();
    let token = Token::default();
    // Snapshot when playback selected the video, not on opening VOT.
    let selected = player::FileIdentity::read(&src).unwrap();
    assert!(Source::open(dir.to_owned(), "film.mp4", &selected, &tools(), &token).is_some());
    replace_same_mtime(&src);
    assert!(Source::open(dir.to_owned(), "film.mp4", &selected, &tools(), &token).is_none());
    let root = volume::save_root(dir).unwrap();
    assert!(Source::inspect(Some(&root), "film.mp4", None, &token).is_none());
    assert!(Source::inspect(Some(&root), "film.mp4", Some(&selected), &token).is_none());
    assert!(selected_source(dir, "film.mp4", &token).path().is_ok());
}

#[test]
fn vot_disk_in_place_mutation_with_restored_mtime_invalidates_source() {
    use std::io::{Seek, SeekFrom};
    let temp = Temp::new();
    let dir = temp.path();
    let src = dir.join("film.mp4");
    fs::write(&src, include_bytes!("../../../tests/fixtures/tones.mp4")).unwrap();
    let token = Token::default();
    let source = selected_source(dir, "film.mp4", &token);
    let original = src.metadata().unwrap();
    // Native filesystem change-time granularity, including on Windows.
    std::thread::sleep(Duration::from_millis(30));
    let mut file = fs::OpenOptions::new().write(true).open(&src).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(&[0xFF]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    restore_mtime(&src, original.modified().unwrap());
    let current = src.metadata().unwrap();
    assert_eq!(current.len(), original.len());
    assert_eq!(current.modified().unwrap(), original.modified().unwrap());
    assert_eq!(source.path(), Err(invalid()));
}

#[test]
fn vot_disk_revalidates_source_after_upload_link_before_put() {
    let temp = Temp::new();
    let dir = temp.path();
    let src = dir.join("film.mp4");
    fs::write(&src, include_bytes!("../../../tests/fixtures/tones.mp4")).unwrap();
    let token = Token::default();
    let source = selected_source(dir, "film.mp4", &token);
    let cache = dir.join("vot-cache");
    vot::directory(&cache).unwrap();
    let api = Mock {
        on_link: Some(Box::new(move || replace_same_mtime(&src))),
        ..Default::default()
    };
    assert!(source.path().is_ok());
    assert_eq!(
        with_share(
            &api,
            &cache,
            (&cache.join("audio.mp4"), None),
            &token,
            &|_| {},
            || {
                // The durable intent already exists; no PUT has begun.
                assert!(pending(&cache));
                source.path().map(|_| ())
            },
            |_| panic!("changed source must never be uploaded or published"),
        ),
        Err(invalid())
    );
    assert_eq!(&*api.history.borrow(), &["link"]);
    assert!(!api.public.get());
    assert!(!pending(&cache));
}

#[test]
fn vot_disk_cancel_during_preflight_clears_only_local_intent() {
    let temp = Temp::new();
    let cache = temp.path();
    let token = Token::default();
    let api = Mock::default();
    assert_eq!(
        with_share(
            &api,
            cache,
            (&cache.join("audio.mp4"), None),
            &token,
            &|_| {},
            || {
                assert!(pending(cache));
                token.store(true, Ordering::Release);
                Ok(())
            },
            |_| panic!("cancelled preflight must not publish"),
        ),
        Err(cancelled())
    );
    assert_eq!(&*api.history.borrow(), &["link"]);
    assert!(!pending(cache));
}

#[test]
fn export_audio_keeps_all_packets_one_track_and_never_replaces_files() {
    use local_video_library::scanner::files::audio::export_audio;
    let temp = Temp::new();
    let dir = temp.path();
    let tools = tools();
    let probe = |file: &Path, args: &[&str]| {
        let result = Command::new(&tools.ffprobe)
            .args(["-v", "error", "-of", "csv=p=0"])
            .args(args)
            .arg(file)
            .output()
            .unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap()
    };
    let packets = |file: &Path, select: &str| {
        let hashes = probe(
            file,
            &[
                "-select_streams",
                select,
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=data_hash",
            ],
        );
        hashes
            .split("SHA256:")
            .skip(1)
            .map(|p| p[..64].to_owned())
            .collect::<Vec<_>>()
    };
    let src = "Собеседование.mp4";
    let bytes = include_bytes!("../../../tests/fixtures/tones.mp4");
    let path = dir.join(src);
    fs::write(&path, bytes).unwrap();
    let original = |track| AudioExport {
        track,
        ..Default::default()
    };
    let save = |i| export_audio(&tools, dir, src, &original(i), &|| false);
    assert!(save(2).is_err());
    assert!(export_audio(&tools, dir, src, &original(1), &|| true).is_err());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    let first = save(0).unwrap();
    let second = save(1).unwrap();
    assert!(second.ends_with(".m4a"));
    assert_ne!(first, second);
    for (name, select) in [(&first, "a:0"), (&second, "a:1")] {
        let output = dir.join(name);
        let info = probe(&output, &["-show_entries", "stream=codec_type"]);
        assert_eq!(info.trim(), "audio");
        let orig = packets(&path, select);
        assert!(orig.len() > 100);
        assert_eq!(orig, packets(&output, "a:0"));
    }
    fs::write(dir.join(&first), "untouched").unwrap();
    assert_ne!(save(0).unwrap(), first);
    assert_eq!(fs::read_to_string(dir.join(&first)).unwrap(), "untouched");
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert!(export_audio(&tools, dir, "../video.mp4", &original(0), &|| false).is_err());
    if let Some(media) = std::env::var_os("LVL_TEST_EXPORT_MKA") {
        fs::copy(media, dir.join("speech.mkv")).unwrap();
        let name = export_audio(&tools, dir, "speech.mkv", &original(0), &|| false).unwrap();
        assert!(name.ends_with(".mka"));
        let hashes = packets(&dir.join("speech.mkv"), "a:0");
        assert!(!hashes.is_empty());
        assert_eq!(hashes, packets(&dir.join(name), "a:0"));
    }
}

#[test]
fn vot_disk_legacy_pending_never_authorizes_cleanup() {
    let dir = Temp::new();
    let api = Mock::default();
    let id = "d".repeat(32);
    let marker = dir.path().join(format!("pending-{id}"));
    fs::write(&marker, &id).unwrap();
    api.missing.set(true);
    assert_eq!(
        recover(&api, dir.path(), &Token::default()),
        Err(manual_cleanup_error())
    );
    assert!(pending(dir.path()));
    assert!(!api.history.borrow().contains(&"trash"));
    api.missing.set(false);
    api.wrong_account.set(true);
    api.public.set(true);
    assert_eq!(
        recover(&api, dir.path(), &Token::default()),
        Err(manual_cleanup_error())
    );
    assert!(pending(dir.path()) && api.public.get());
    assert!(api.remote.borrow().is_none());
    assert!(api.history.borrow().is_empty());
}

#[test]
fn vot_disk_upload_intent_survives_unverified_put_and_metadata() {
    for scenario in ["reply lost", "cancel", "bad binding", "wrong folder"] {
        let temp = Temp::new();
        let cache = temp.path();
        let token = Token::default();
        let api = Mock {
            intent_cache: Some(cache.to_owned()),
            lost_upload_reply: scenario == "reply lost",
            cancel_upload: (scenario == "cancel").then(|| token.clone()),
            invalid_binding: scenario == "bad binding",
            change_folder_on_upload: scenario == "wrong folder",
            ..Default::default()
        };
        assert_eq!(
            with_share(
                &api,
                cache,
                (&cache.join("audio.mp4"), None),
                &token,
                &|_| {},
                || Ok(()),
                |_| panic!("unverified upload must not be published"),
            ),
            Err(manual_cleanup_error())
        );
        let id = api.remote.borrow().clone().unwrap();
        let marker = cache.join(format!("pending-{id}"));
        let data = fs::read_to_string(&marker).unwrap();
        let folder = vot::hex(&Sha256::digest(b"owner:folder"));
        assert_eq!(data, format!("{id}:{folder}:"));
        assert!(!api.public.get());

        // Even positive metadata in the correct account cannot authorize
        // the removal of an object whose upload was never bound.
        api.wrong_folder.set(false);
        assert_eq!(
            recover(&api, cache, &Token::default()),
            Err(manual_cleanup_error())
        );
        assert!(pending(cache) && marker.is_file());
        assert_eq!(&*api.history.borrow(), &["link", "upload"]);
    }
}

#[test]
fn vot_disk_manual_cleanup_errors_are_also_notice_worthy() {
    assert_eq!(cleanup_notice(Some(cleanup_error())), Some(cleanup_error()));
    assert_eq!(
        cleanup_notice(Some(manual_cleanup_error())),
        Some(manual_cleanup_error())
    );
    assert_eq!(cleanup_notice(Some(cancelled())), None);
    assert_eq!(cleanup_notice(None), None);
}

#[test]
fn vot_disk_unexpected_public_fields_never_count_as_revoked() {
    for body in [
        r#"{"resource_id":"owner:123","public_url":false}"#,
        r#"{"resource_id":"owner:123","public_key":42}"#,
        r#"{"resource_id":"owner:123","public_url":{}}"#,
    ] {
        assert_eq!(sharing(body), Ok(true));
    }
    assert_eq!(
        sharing(r#"{"resource_id":"owner:123","public_url":null}"#),
        Ok(false)
    );
    assert!(sharing("broken").is_err());
}

fn bound_marker(id: &str) -> String {
    let folder = vot::hex(&Sha256::digest(b"owner:folder"));
    let object = vot::hex(&Sha256::digest(b"owner:123"));
    format!("{id}:{folder}:{object}")
}

#[test]
fn vot_disk_pending_links_are_not_cleanup_authority() {
    let temp = Temp::new();
    let cache = temp.path();
    let id = "b".repeat(32);
    let marker = cache.join(format!("pending-{id}"));
    let victim = cache.join("unrelated");
    let content = bound_marker(&id);
    fs::write(&victim, &content).unwrap();
    fs::hard_link(&victim, &marker).unwrap();
    let api = Mock::default();
    assert_eq!(
        recover(&api, cache, &Token::default()),
        Err(manual_cleanup_error())
    );
    assert!(pending(cache) && marker.is_file());
    assert_eq!(fs::read_to_string(&victim).unwrap(), content);
    assert!(api.remote.borrow().is_none());
    #[cfg(unix)]
    {
        fs::remove_file(&marker).unwrap();
        std::os::unix::fs::symlink(&victim, &marker).unwrap();
        assert_eq!(
            recover(&api, cache, &Token::default()),
            Err(manual_cleanup_error())
        );
        assert!(marker.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&victim).unwrap(), content);
        assert!(api.remote.borrow().is_none());
    }
}

#[test]
fn vot_disk_changed_pending_path_is_never_appended_or_unlinked() {
    for action in ["revoke", "trash"] {
        let temp = Temp::new();
        let cache = temp.path();
        let id = "c".repeat(32);
        let marker = cache.join(format!("pending-{id}"));
        let original = cache.join("original-marker");
        let victim = cache.join("unrelated");
        let content = bound_marker(&id);
        fs::write(&marker, &content).unwrap();
        fs::write(&victim, &content).unwrap();
        let hook: Box<dyn Fn(&str)> = {
            let (marker, original, victim) = (marker.clone(), original.clone(), victim.clone());
            Box::new(move |_| {
                fs::rename(&marker, &original).unwrap();
                if action == "revoke" {
                    fs::hard_link(&victim, &marker).unwrap();
                } else {
                    // Replacement with the same valid content and only one
                    // link still differs from the original open file.
                    fs::copy(&original, &marker).unwrap();
                }
            })
        };
        let (on_revoke, on_trash) = if action == "revoke" {
            (Some(hook), None)
        } else {
            (None, Some(hook))
        };
        let api = Mock {
            public: Cell::new(true),
            on_revoke,
            on_trash,
            ..Default::default()
        };
        assert_eq!(
            recover(&api, cache, &Token::default()),
            Err(manual_cleanup_error())
        );
        assert!(!api.public.get());
        assert!(pending(cache) && marker.is_file() && original.is_file());
        assert_eq!(fs::read_to_string(&victim).unwrap(), content);
        if action == "revoke" {
            assert_eq!(fs::read_to_string(&marker).unwrap(), content);
            assert_eq!(fs::read_to_string(&original).unwrap(), content);
            assert!(!api.history.borrow().contains(&"trash"));
        } else {
            let revoked = format!("{content}!");
            assert_eq!(fs::read_to_string(&marker).unwrap(), revoked);
            assert_eq!(fs::read_to_string(&original).unwrap(), revoked);
            assert!(api.history.borrow().contains(&"trash"));
        }
    }
}

#[test]
fn vot_disk_changed_intent_cannot_be_removed_on_preflight_failure() {
    let temp = Temp::new();
    let cache = temp.path();
    let api = Mock::default();
    let replacement = b"unrelated";
    assert_eq!(
        with_share(
            &api,
            cache,
            (&cache.join("audio.mp4"), None),
            &Token::default(),
            &|_| {},
            || {
                let id = api.remote.borrow().clone().unwrap();
                let marker = cache.join(format!("pending-{id}"));
                fs::rename(&marker, cache.join("original-marker")).unwrap();
                fs::write(&marker, replacement).unwrap();
                Err(invalid())
            },
            |_| panic!("failed preflight must not publish"),
        ),
        Err(manual_cleanup_error())
    );
    let id = api.remote.borrow().clone().unwrap();
    let marker = cache.join(format!("pending-{id}"));
    assert_eq!(fs::read(&marker).unwrap(), replacement);
    assert_eq!(&*api.history.borrow(), &["link"]);
    assert!(pending(cache));
}

#[test]
fn export_audio_mp3_checks_bitrate_duration_folder_and_cancellation() {
    use local_video_library::scanner::files::audio::{Destination, export_audio};
    let temp = Temp::new();
    let dir = temp.path();
    let tools = tools();
    let dest = dir.join("Для прослушивания");
    fs::create_dir(&dest).unwrap();
    let folder = Destination::select(&dest).unwrap();
    let options = |track, kbps| AudioExport {
        track,
        mp3_kbps: Some(kbps),
        folder: Some(folder.clone()),
    };
    let src = "Беседа.mp4";
    let original = include_bytes!("../../../tests/fixtures/tones.mp4");
    fs::write(dir.join(src), original).unwrap();
    let save = |video: &str, track, kbps| {
        export_audio(&tools, dir, video, &options(track, kbps), &|| false)
    };
    let probe = |file: &Path, entries: &str| {
        let data = Command::new(&tools.ffprobe)
            .args(["-v", "error", "-of", "csv=p=0", "-show_entries", entries])
            .arg(file)
            .output()
            .unwrap();
        assert!(data.status.success());
        String::from_utf8(data.stdout).unwrap().trim().to_owned()
    };
    let verify = |video: &str, track, kbps, duration: f64, channels| {
        let name = save(video, track, kbps).unwrap();
        assert!(name.ends_with(".mp3") && !dir.join(&name).exists());
        let path = dest.join(name);
        let streams = probe(&path, "stream=codec_name,channels,bit_rate");
        assert_eq!(streams, format!("mp3,{channels},{}", kbps * 1000));
        let seconds = probe(&path, "format=duration").parse::<f64>().unwrap();
        assert!((seconds - duration).abs() < 0.1, "{video}: {seconds} s");
        eprintln!("{video}, track {} -> {streams}, {seconds:.3} s", track + 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        path
    };
    fs::write(
        dir.join("silent.mp4"),
        include_bytes!("../../../tests/fixtures/colors.mp4"),
    )
    .unwrap();
    assert!(save("silent.mp4", 0, 128).is_err());
    assert!(save(src, 2, 192).is_err());
    assert!(save(src, 0, 500).is_err());
    assert!(
        export_audio(&tools, dir, src, &options(0, 128), &|| {
            fs::read_dir(&dest)
                .unwrap()
                .any(|e| e.unwrap().path().join("audio.part").is_file())
        })
        .is_err()
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    let another = Temp::new();
    let mut outside = options(0, 128);
    outside.folder = Some(Destination::select(another.path()).unwrap());
    assert_eq!(
        export_audio(&tools, dir, src, &outside, &|| false)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(another.path()).unwrap().count(), 0);
    let first = verify(src, 0, 192, 8., 1);
    let bytes = fs::read(&first).unwrap();
    for kbps in [64, 96, 128, 192, 256, 320] {
        let path = verify(src, 1, kbps, 8., 1);
        assert_ne!(bytes, fs::read(path).unwrap());
    }
    assert_eq!(fs::read(&first).unwrap(), bytes);
    assert_eq!(fs::read(dir.join(src)).unwrap(), original);
    fs::write(
        dir.join("streams.mp4"),
        include_bytes!("../../../tests/fixtures/streams.mp4"),
    )
    .unwrap();
    verify("streams.mp4", 1, 128, 2., 1);
    if let Some(extra) = std::env::var_os("LVL_TEST_EXPORT_DIR") {
        for video in [
            "stereo.mov",
            "surround.mkv",
            "speech.webm",
            "low.avi",
            "broadcast.ts",
        ] {
            fs::copy(Path::new(&extra).join(video), dir.join(video)).unwrap();
            verify(
                video,
                0,
                320,
                3.,
                if matches!(video, "low.avi" | "speech.webm") {
                    1
                } else {
                    2
                },
            );
        }
    }
    fs::rename(&dest, dir.join("moved")).unwrap();
    fs::create_dir(&dest).unwrap();
    assert!(save(src, 0, 192).is_err());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
}

#[test]
fn vot_disk_lost_put_rebinds_only_the_same_bytes_in_the_correct_folder() {
    let dir = Temp::new();
    let cache = dir.path();
    let file = cache.join("audio.mp4");
    fs::write(&file, b"mock").unwrap();
    let token = Token::default();
    let proof = upload_digest(&file, &token).unwrap();
    let mut api = Mock {
        lost_upload_reply: true,
        upload_hash: Some("1".repeat(64)),
        ..Default::default()
    };
    assert!(
        with_share(
            &api,
            cache,
            (&file, Some(proof.clone())),
            &token,
            &|_| {},
            || Ok(()),
            |_| panic!()
        )
        .is_err()
    );
    assert!(pending(cache));
    assert!(recover(&api, cache, &token).is_err());
    assert!(!api.history.borrow().contains(&"trash"));
    api.upload_hash = Some(proof);
    recover(&api, cache, &token).unwrap();
    assert!(!pending(cache));
    assert!(api.history.borrow().contains(&"trash"));
}

#[test]
fn vot_disk_expired_token_keeps_retry_and_reports_reauthorization() {
    let temp = Temp::new();
    let api = Mock::default();
    let token = Token::default();
    let result = with_share(
        &api,
        temp.path(),
        (&temp.path().join("audio.mp4"), None),
        &token,
        &|_| {},
        || Ok(()),
        |_| {
            api.denied.set(true);
            Ok(())
        },
    );
    assert_eq!(result, Err(invalid_token()));
    assert!(pending(temp.path()) && api.public.get());
    assert_eq!(recover(&api, temp.path(), &token), Err(invalid_token()));
    api.denied.set(false);
    api.disconnect.set(true);
    assert_eq!(recover(&api, temp.path(), &token), Err(cleanup_error()));
    assert!(pending(temp.path()));
    api.disconnect.set(false);
    assert_eq!(recover(&api, temp.path(), &token), Ok(()));
    assert!(!pending(temp.path()) && !api.public.get());
}
