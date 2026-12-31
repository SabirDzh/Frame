mod common;
use common::Temp;
use local_video_library::{
    db::Db,
    volume::{VolumeStatus, inspect_volume, resolve_root_path, save_root},
};
use std::fs;

#[test]
fn volume_identity_ignores_path_and_preserves_history_on_disconnect() {
    let dir = Temp::new();
    let folder = dir.path().join("Видео ' # % _");
    fs::create_dir(&folder).unwrap();
    let a = inspect_volume(dir.path()).unwrap();
    let b = inspect_volume(&folder).unwrap();
    assert_eq!(a, b);
    let root = save_root(&folder).unwrap();
    assert!(!root.relative_root.contains(':'));
    assert!(!root.relative_root.starts_with('/'));
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    db.save_library_root(&root).unwrap();
    let id = db.upsert_scanned_file("movie.mp4", 1, 2).unwrap();
    db.save_position(id, 503).unwrap();
    let mut unplugged = db.library_root().unwrap().unwrap();
    unplugged.volume_guid = r"\\?\Volume{ffffffff-ffff-ffff-ffff-ffffffffffff}\".into();
    assert_eq!(resolve_root_path(&unplugged), VolumeStatus::Disconnected);
    assert_eq!(db.position(id).unwrap(), Some(503));
    assert_eq!(db.library_root().unwrap().as_ref(), Some(&root));
    assert_eq!(
        resolve_root_path(&root),
        VolumeStatus::Available(folder.canonicalize().unwrap())
    );
    let mut wrong_serial = root.clone();
    wrong_serial.volume_serial ^= 1;
    assert_eq!(resolve_root_path(&wrong_serial), VolumeStatus::Disconnected);
    let mut malicious = root;
    malicious.relative_root = "../escape".into();
    assert_eq!(resolve_root_path(&malicious), VolumeStatus::Disconnected);
}

#[test]
fn volume_long_unicode_root_is_lossless() {
    let dir = Temp::new();
    let mut nested = dir.path().to_path_buf();
    for _ in 0..15 {
        nested.push("длинная папка с пробелами");
    }
    fs::create_dir_all(&nested).unwrap();
    let root = save_root(&nested).unwrap();
    assert!(root.relative_root.chars().count() > 260);
    assert_eq!(
        resolve_root_path(&root),
        VolumeStatus::Available(nested.canonicalize().unwrap())
    );
}

use local_video_library::{
    config::AppPaths,
    db::FeedQuery,
    scanner::{
        media_tools::MediaTools,
        worker::{IndexerController, Phase},
    },
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

fn tools() -> MediaTools {
    let dir = std::env::var_os("LVL_TEST_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/media-tools");
            let arch = if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x86_64"
            };
            if cfg!(target_os = "macos") && media.join(arch).is_dir() {
                media.join(arch)
            } else {
                media.join(std::env::consts::OS)
            }
        });
    let tools = MediaTools::from_directory(&dir);
    assert!(
        tools.ffprobe.is_file() && tools.ffmpeg.is_file(),
        "Install the approved build in {dir:?} or set LVL_TEST_TOOLS"
    );
    tools
}

#[test]
fn text_tracks_probe_two_languages_and_local_timing_without_source_changes() {
    let dir = Temp::new();
    let video = include_bytes!("fixtures/words.mkv");
    let file = dir.path().join("Закат.mkv");
    fs::write(&file, video).unwrap();
    fs::write(
        dir.path().join("Закат.srt"),
        "1\n00:00:01,100 --> 00:00:02,800\n<i>ONE</i>\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Закат.vtt"),
        "WEBVTT\n\n00:01.200 --> 00:04.000\nTWO\n",
    )
    .unwrap();
    let tracks =
        local_video_library::scanner::subtitles::read(&tools(), dir.path(), "Закат.mkv", &|| false)
            .unwrap();
    assert_eq!(tracks.len(), 4);
    assert_eq!(tracks[0].cues[0].text, "ONE");
    assert_eq!(tracks[1].cues[0].start, 1200);
    assert!(tracks[2].label.contains("rus") && tracks[3].label.contains("eng"));
    assert_eq!(tracks[2].cues.len(), 3);
    assert_eq!(tracks[2].cues[0].text, "Солнце садится за лесом.");
    assert_eq!(tracks[3].cues[1].text, "Birds fly over the lake.");
    assert_eq!(
        (tracks[3].cues[1].start, tracks[3].cues[1].end),
        (9050, 19000)
    );
    assert_eq!(fs::read(file).unwrap(), video);
    // A linked document must not be offered for upload as an adjacent SRT.
    fs::hard_link(dir.path().join("Закат.srt"), dir.path().join("чужой.txt")).unwrap();
    let safe =
        local_video_library::scanner::subtitles::read(&tools(), dir.path(), "Закат.mkv", &|| false)
            .unwrap();
    assert_eq!(safe.len(), 3);
    assert!(safe.iter().all(|t| !t.label.contains("SRT")));
}

fn new_library(tmp: &Temp) -> (PathBuf, AppPaths, Db) {
    let source = tmp.path().join("Видео");
    let data = tmp.path().join("LocalVideoLibrary");
    let paths = AppPaths {
        db: data.join("test.sqlite"),
        thumbs: data.join("thumbs"),
        logs: data.join("logs"),
        data,
    };
    for d in [&source, &paths.thumbs, &paths.logs] {
        fs::create_dir_all(d).unwrap();
    }
    let db = Db::open(&paths.db).unwrap();
    db.save_library_root(&save_root(&source).unwrap()).unwrap();
    (source, paths, db)
}
fn fixture(file: &Path, short: bool) {
    let input = if short {
        "color=c=red:size=160x120:rate=10:duration=0.4"
    } else {
        "testsrc2=size=480x270:rate=10:duration=2.4"
    };
    generate_video(file, input);
}

fn generate_video(file: &Path, input: &str) {
    let result = Command::new(tools().ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            input,
            "-c:v",
            "mpeg4",
            "-threads",
            "1",
            "-n",
        ])
        .args([file])
        .status()
        .unwrap();
    assert!(result.success());
}
fn wait_phase(ctrl: &IndexerController, phase: Phase) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = ctrl.state();
        if state.phase == phase {
            return;
        }
        assert!(
            Instant::now() < deadline && state.phase != Phase::Faulted,
            "expected {phase:?}, saw {state:?}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
#[cfg(unix)]
fn bundled_tools_must_be_in_a_real_directory() {
    let temp = Temp::new();
    let (_, paths, db) = new_library(&temp);
    db.set_user_paused(true).unwrap();
    let helpers = temp.path().join("Helpers");
    std::os::unix::fs::symlink(tools().ffmpeg.parent().unwrap(), &helpers).unwrap();
    assert!(IndexerController::start(paths, MediaTools::from_directory(&helpers)).is_err());
}

#[test]
fn unavailable_tool_preserves_pending_jobs_and_recovers_after_repair() {
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    for name in ["one.mp4", "two.mp4", "three.mp4"] {
        fixture(&source.join(name), true);
    }
    let mut broken = tools();
    // Simulate an incomplete unpack using an empty file in the test directory.
    // Windows refuses the invalid executable, macOS refuses a non-executable file.
    broken.ffprobe = temp
        .path()
        .join(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
    fs::File::create(&broken.ffprobe).unwrap();
    let ctrl = IndexerController::start(paths.clone(), broken).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(ctrl.state().phase, Phase::Faulted | Phase::Idle) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let counts = db.queue_counts().unwrap();
    assert_eq!((counts.done, counts.pending, counts.failed), (0, 3, 0));
    assert_eq!(ctrl.state().phase, Phase::Faulted);
    assert!(
        ctrl.state()
            .last_error
            .as_deref()
            .is_some_and(|s| s.contains("ffprobe"))
    );
    ctrl.shutdown();
    let next = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&next, Phase::Idle);
    assert_eq!(db.queue_counts().unwrap().done, 3);
    next.shutdown();
}

#[test]
fn exactly_one_second_uses_first_frame_and_restarts_keep_cached_results() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let movie = source.join("Ровно секунда.mp4");
    generate_video(&movie, "color=c=red:size=64x64:rate=25:duration=1");
    let bytes = fs::read(&movie).unwrap();
    fs::write(source.join("broken.mkv"), b"broken").unwrap();
    for pass in 0..2 {
        let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
        wait_phase(&ctrl, Phase::Idle);
        let counts = db.queue_counts().unwrap();
        assert_eq!((counts.done, counts.failed, counts.pending), (1, 1, 0));
        let state = ctrl.state();
        assert_eq!(
            (state.generated, state.failed),
            if pass == 0 { (1, 1) } else { (0, 0) }
        );
        let card = db
            .query_feed(&FeedQuery::default())
            .unwrap()
            .into_iter()
            .find(|c| c.rel_path == "Ровно секунда.mp4")
            .unwrap();
        assert_eq!(card.duration_ms, Some(1000));
        let jpeg = paths
            .preview_bytes(card.id, card.thumb_path.as_deref().unwrap())
            .unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
        assert_eq!(fs::read(&movie).unwrap(), bytes);
        ctrl.shutdown();
    }
}

#[test]
fn prioritizes_visible_pending_video_and_rejects_typescript() {
    use local_video_library::scanner::{scan_directory, worker::IndexEvent};
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    fixture(&source.join("first.mp4"), false);
    fixture(&source.join("stream.ts"), false);
    fs::write(source.join("source.ts"), "const source: number = 42;").unwrap();
    let stats = scan_directory(&source, &db).unwrap();
    assert_eq!(stats.matched, 2);
    let visible = db.query_feed(&FeedQuery::default()).unwrap()[0].id;
    assert_ne!(visible, db.next_pending_job().unwrap().unwrap().video_id);
    db.set_user_paused(true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let ctrl = IndexerController::start_notifying(paths, tools(), move |event| {
        if let IndexEvent::Card(id) = event {
            let _ = tx.send(id);
        }
    })
    .unwrap();
    wait_phase(&ctrl, Phase::Paused);
    ctrl.prioritize(visible);
    ctrl.prioritize(visible);
    ctrl.prioritize(i64::MAX);
    ctrl.resume_user();
    assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), visible);
    wait_phase(&ctrl, Phase::Idle);
    assert_eq!(db.queue_counts().unwrap().done, 2);
    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 2);
    ctrl.shutdown();
}

#[test]
fn worker_pause_persists_and_player_does_not_override_user_pause() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    fs::write(source.join("bad.mp4"), b"invalid").unwrap();
    db.set_user_paused(true).unwrap();
    let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&ctrl, Phase::Paused);
    ctrl.set_player_active(true);
    ctrl.resume_user();
    assert!(ctrl.state().player_active);
    ctrl.pause_user();
    ctrl.set_player_active(false);
    ctrl.shutdown();
    assert!(db.user_paused().unwrap());
    assert_eq!(db.queue_counts().unwrap().failed, 0);
    let next = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&next, Phase::Paused);
    next.resume_user();
    wait_phase(&next, Phase::Idle);
    next.set_player_active(true);
    wait_phase(&next, Phase::Paused);
    next.set_player_active(false);
    wait_phase(&next, Phase::Idle);
    next.shutdown();
    assert!(!db.user_paused().unwrap());
    assert_eq!(db.queue_counts().unwrap().failed, 1);
}

#[test]
fn real_media_short_long_broken_and_incremental_restart() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let short = source.join("короткое ' 100%_#.mkv");
    let normal = source.join("обычное.mp4");
    fixture(&short, true);
    fixture(&normal, false);
    let original = fs::read(&normal).unwrap();
    fs::write(source.join("broken.mp4"), b"not an mp4").unwrap();
    fs::write(source.join("broken.mkv"), b"garbage").unwrap();
    fs::write(
        source.join("playlist.mp4"),
        "#EXTM3U\n#EXTINF:5,\nобычное.mp4\n".as_bytes(),
    )
    .unwrap();
    let run = || {
        let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
        wait_phase(&ctrl, Phase::Idle);
        let state = ctrl.state();
        ctrl.shutdown();
        state
    };
    let first = run();
    println!("first scan: {first:?}");
    assert_eq!((first.generated, first.failed), (2, 3));
    let rows = db.query_feed(&FeedQuery::default()).unwrap();
    let mut before = Vec::new();
    for card in &rows {
        if card.status == "failed" {
            assert!(card.error_msg.is_some());
            continue;
        }
        let jpg = paths.thumbs.join(card.thumb_path.as_ref().unwrap());
        let bytes = fs::read(&jpg).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xd8]);
        assert!(bytes.ends_with(&[0xff, 0xd9]));
        let expected = if card.rel_path.ends_with(".mkv") {
            (400, [0, 240, 1, 64])
        } else {
            (2400, [0, 180, 1, 64])
        };
        assert_eq!(card.duration_ms, Some(expected.0));
        assert!(bytes.windows(4).any(|s| s == expected.1));
        before.push((jpg.clone(), fs::metadata(jpg).unwrap().modified().unwrap()));
    }
    let log = paths.logs.join("indexer.log");
    let errors = fs::read_to_string(&log).unwrap();
    assert_eq!(errors.lines().count(), 3);
    let second = run();
    println!("unchanged: {second:?}");
    assert_eq!((second.generated, second.failed), (0, 0));
    assert_eq!(fs::read_to_string(&log).unwrap(), errors);
    assert_eq!(fs::read(&normal).unwrap(), original);
    for (jpg, mtime) in before {
        assert_eq!(fs::metadata(jpg).unwrap().modified().unwrap(), mtime);
    }
    fs::copy(&normal, source.join("new.MP4")).unwrap();
    let shifted = fs::metadata(&normal).unwrap().modified().unwrap() + Duration::from_secs(5);
    // Test fixture only. Alter the timestamp without granting access to write video contents.
    let mut attrs = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES;
        attrs.access_mode(FILE_WRITE_ATTRIBUTES);
    }
    #[cfg(unix)]
    attrs.read(true);
    attrs.open(&normal).unwrap().set_modified(shifted).unwrap();
    let last = run();
    println!("one new, one changed: {last:?}");
    assert_eq!((last.generated, last.failed), (2, 0));
    assert_eq!(db.queue_counts().unwrap().done, 3);
}

#[test]
fn worker_marks_timeout_once_without_losing_queue() {
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    for file in ["a.mp4", "b.mp4"] {
        fs::write(source.join(file), b"invalid").unwrap();
    }
    let mut config = tools();
    config.timeout = Duration::from_nanos(1);
    let ctrl = IndexerController::start(paths.clone(), config).unwrap();
    wait_phase(&ctrl, Phase::Idle);
    ctrl.shutdown();
    assert_eq!(db.queue_counts().unwrap().failed, 2);
    assert!(
        db.query_feed(&FeedQuery::default())
            .unwrap()
            .iter()
            .all(|v| v.error_msg.as_ref().unwrap().contains("timeout"))
    );
    let next = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&next, Phase::Idle);
    assert_eq!(next.state().failed, 0);
    next.shutdown();
}

#[test]
fn active_indexing_pauses_and_restarts_from_pending_with_history() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let initial = source.join("clip.mp4");
    fixture(&initial, false);
    for i in 0..5 {
        fs::hard_link(&initial, source.join(format!("copy-{i}.mp4"))).unwrap();
    }
    let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
    let start = Instant::now();
    loop {
        if ctrl.state().generated > 0 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            ctrl.state()
        );
        thread::sleep(Duration::from_millis(5));
    }
    ctrl.set_player_active(true);
    wait_phase(&ctrl, Phase::Paused);
    let before = db.queue_counts().unwrap();
    assert!(before.pending > 0 && before.done > 0 && before.failed == 0);
    let card = db
        .query_feed(&FeedQuery::default())
        .unwrap()
        .into_iter()
        .find(|c| c.status == "done")
        .unwrap();
    db.save_position(card.id, 800).unwrap();
    let cache = paths.thumbs.join(card.thumb_path.unwrap());
    let modified = fs::metadata(&cache).unwrap().modified().unwrap();
    thread::sleep(Duration::from_millis(150));
    assert_eq!(before, db.queue_counts().unwrap());
    ctrl.pause_user();
    ctrl.set_player_active(false);
    ctrl.shutdown();
    assert_eq!(ctrl.state().phase, Phase::Stopped);
    let next = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&next, Phase::Paused);
    assert_eq!(before, db.queue_counts().unwrap());
    next.resume_user();
    wait_phase(&next, Phase::Idle);
    assert_eq!(next.state().generated, before.pending as u64);
    assert_eq!(db.queue_counts().unwrap().done, 6);
    assert_eq!(db.position(card.id).unwrap(), Some(800));
    assert_eq!(fs::metadata(cache).unwrap().modified().unwrap(), modified);
    next.shutdown();
}

#[test]
fn disconnected_status_survives_pause_until_reconnect() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let id = db.upsert_scanned_file("offline.mp4", 15, 10).unwrap();
    db.save_position(id, 101).unwrap();
    fs::remove_dir(&source).unwrap(); // Empty synthetic mount. No source file is removed.
    let ctrl = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&ctrl, Phase::Disconnected);
    ctrl.pause_user();
    wait_phase(&ctrl, Phase::Paused);
    ctrl.resume_user();
    let start = Instant::now();
    while ctrl.state().phase == Phase::Paused && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ctrl.state().phase, Phase::Disconnected);
    assert_eq!(db.queue_counts().unwrap().pending, 1);
    fs::create_dir(&source).unwrap();
    fixture(&source.join("offline.mp4"), false);
    ctrl.request_scan();
    wait_phase(&ctrl, Phase::Idle);
    assert_eq!(db.position(id).unwrap(), Some(101));
    assert_eq!(db.queue_counts().unwrap().done, 1);
    ctrl.shutdown();
}

#[test]
fn real_thumbnail_in_a_long_unicode_path() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let mut folder = source.clone();
    for _ in 0..13 {
        folder.push("много пробелов и букв");
    }
    fs::create_dir_all(&folder).unwrap();
    let name = if cfg!(windows) {
        "Конец ' & %03d #.MP4"
    } else {
        "Конец \" ' & %03d #.MP4"
    };
    let video = folder.join(name);
    let temp = tmp.path().join("input.mp4");
    fixture(&temp, false);
    fs::copy(&temp, &video).unwrap();
    let initial = fs::metadata(&video).unwrap().modified().unwrap();
    assert!(video.as_os_str().to_string_lossy().chars().count() > 260);
    let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&ctrl, Phase::Idle);
    let card = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    assert_eq!(card.status, "done", "{card:?}");
    assert!(card.rel_path.ends_with(name));
    assert!(paths.thumbs.join(card.thumb_path.unwrap()).is_file());
    assert_eq!(fs::metadata(&video).unwrap().modified().unwrap(), initial);
    assert_eq!(fs::read(video).unwrap(), fs::read(temp).unwrap());
    ctrl.shutdown();
}

#[test]
fn a_log_hard_link_cannot_modify_a_video() {
    let tmp = Temp::new();
    let (source, paths, _db) = new_library(&tmp);
    let media = source.join("damaged.mkv");
    let bytes = b"broken mkv bytes";
    fs::write(&media, bytes).unwrap();
    fs::hard_link(&media, paths.logs.join("indexer.log")).unwrap();
    let ctrl = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&ctrl, Phase::Idle);
    assert_eq!(fs::read(&media).unwrap(), bytes);
    assert!(ctrl.state().last_error.is_some());
    ctrl.shutdown();
}

#[test]
fn single_worker_owns_the_queue_until_shutdown() {
    let tmp = Temp::new();
    let (_source, paths, db) = new_library(&tmp);
    db.set_user_paused(true).unwrap();
    let first = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&first, Phase::Paused);
    assert!(IndexerController::start(paths.clone(), tools()).is_err());
    first.shutdown();
    let second = IndexerController::start(paths, tools()).unwrap();
    second.shutdown();
}

#[test]
fn closing_during_indexing_preserves_the_queue_and_last_position() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let initial = source.join("sample.mp4");
    fixture(&initial, false);
    for i in 1..8 {
        fs::hard_link(&initial, source.join(format!("copy-{i}.mp4"))).unwrap();
    }
    let ctrl = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&ctrl, Phase::Indexing);
    let id = db.query_feed(&FeedQuery::default()).unwrap()[0].id;
    let db_path = paths.db.clone();
    let writer = thread::spawn(move || {
        let history = Db::open(&db_path).unwrap();
        for pos in 1..=64 {
            history.save_position(id, pos * 20).unwrap();
        }
    });
    ctrl.set_player_active(true);
    ctrl.pause_user();
    ctrl.shutdown();
    writer.join().unwrap();
    assert_eq!(ctrl.state().phase, Phase::Stopped);
    drop(db);
    let check = Db::open(&paths.db).unwrap();
    assert_eq!(check.position(id).unwrap(), Some(1280));
    assert!(check.user_paused().unwrap());
    let counts = check.queue_counts().unwrap();
    assert_eq!(counts.pending + counts.done, 8);
    assert_eq!(counts.failed, 0);
    assert!(counts.pending > 0);
    assert!(
        !paths
            .thumbs
            .read_dir()
            .unwrap()
            .any(|entry| entry.unwrap().file_type().unwrap().is_dir())
    );
}

#[test]
fn picking_another_root_keeps_relative_paths_thumbnails_and_history_separate() {
    use local_video_library::volume::{child_directories, local_directory};
    let temp = Temp::new();
    let (a, base, original) = new_library(&temp);
    let b = a.join("Другой каталог %_");
    fs::create_dir(&b).unwrap();
    assert!(child_directories(&a).unwrap().contains(&b));
    assert_eq!(local_directory(&b).unwrap(), b.canonicalize().unwrap());
    let first = save_root(&a).unwrap();
    let second = save_root(&b).unwrap();
    assert_eq!(original.active_library().unwrap(), 0);
    let slot = original.library_slot(&second).unwrap();
    assert!(slot > 0);
    let paths = base.library(slot).unwrap();
    let other = Db::open(&paths.db).unwrap();
    other.save_library_root(&second).unwrap();
    assert_ne!(base.thumbs, paths.thumbs);
    for (db, dir, position) in [(&original, &base, 10), (&other, &paths, 55)] {
        let id = db.upsert_scanned_file("film.mp4", 8, 3).unwrap();
        db.save_position(id, position).unwrap();
        fs::write(dir.thumbs.join("1.jpg"), [0xff, 0xd8, position as u8]).unwrap();
        assert_eq!(dir.preview_bytes(1, "1.jpg").unwrap()[2], position as u8);
        assert!(dir.preview_bytes(1, "../1.jpg").is_none());
        assert!(dir.preview_bytes(2, "1.jpg").is_none());
    }
    original.activate_library(slot).unwrap();
    drop(original);
    let registry = Db::open(&base.db).unwrap();
    assert_eq!(registry.active_library().unwrap(), slot);
    assert_eq!(registry.library_slot(&second).unwrap(), slot);
    assert!(registry.activate_library(1000).is_err());
    assert_eq!(registry.active_library().unwrap(), slot);
    registry
        .activate_library(registry.library_slot(&first).unwrap())
        .unwrap();
    assert_eq!(registry.active_library().unwrap(), 0);
    assert_eq!(registry.position(1).unwrap(), Some(10));
    assert_eq!(other.position(1).unwrap(), Some(55));
}

#[test]
fn index_events_follow_commits_and_no_refresh_is_sent_for_cached_files() {
    use local_video_library::scanner::worker::IndexEvent;
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    fixture(&source.join("Готово.mp4"), true);
    fs::write(source.join("Ошибка.mp4"), b"broken").unwrap();
    for round in 0..2 {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = IndexerController::start_notifying(paths.clone(), tools(), move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let mut ids = Vec::new();
        let mut seen = false;
        let mut found = 0;
        loop {
            let event = rx.recv_timeout(Duration::from_secs(30)).unwrap();
            match event {
                IndexEvent::Progress(n) => {
                    assert!(!seen && n > found && n <= 2);
                    let count = db.count_feed(&FeedQuery::default()).unwrap();
                    assert!(count == 0 || count == 2, "partial snapshot published");
                    found = n;
                }
                IndexEvent::Scanned(counts, changed) => {
                    assert_eq!(changed, round == 0);
                    assert!(found > 0, "missing live file count");
                    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 2);
                    assert!(db.snapshot_ready().unwrap());
                    assert_eq!(counts.pending, if round == 0 { 2 } else { 0 });
                    seen = true;
                }
                IndexEvent::Card(id) => {
                    assert!(seen);
                    let card = db.video_card(id).unwrap().unwrap();
                    assert!(card.status == "done" || card.status == "failed");
                    if card.status == "done" {
                        assert!(paths.preview_bytes(id, &card.thumb_path.unwrap()).is_some());
                    }
                    ids.push(id);
                }
                IndexEvent::State
                    if seen
                        && worker.state().phase == Phase::Idle
                        && ids.len() == if round == 0 { 2 } else { 0 } =>
                {
                    break;
                }
                IndexEvent::State => {}
            }
        }
        assert!(rx.try_iter().all(|e| !matches!(e, IndexEvent::Card(_))));
        if round == 0 {
            assert_ne!(ids[0], ids[1]);
        }
        worker.shutdown();
    }
}

#[test]
fn playback_handshake_stops_indexing_and_keeps_manual_pause() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    fixture(&source.join("Тест.mp4"), false);
    let worker = IndexerController::start(paths, tools()).unwrap();
    assert!(worker.pause_for_playback(Duration::from_secs(8)));
    assert_eq!(worker.state().phase, Phase::Paused);
    let before = db.queue_counts().unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(before, db.queue_counts().unwrap());
    worker.pause_user();
    worker.set_player_active(false);
    assert!(worker.state().user_paused);
    assert!(worker.pause_for_playback(Duration::from_secs(8)));
    worker.set_player_active(false);
    worker.resume_user();
    wait_phase(&worker, Phase::Idle);
    assert_eq!(db.queue_counts().unwrap().done, 1);
    worker.shutdown();
}

#[test]
fn libvlc_stop_and_reopen_while_decoding() {
    use local_video_library::player::{State, VlcPlayer};
    use std::process::Stdio;

    // LibVLC writes decoder failures to native stderr, outside libtest's
    // capture. Isolate that stream and bound the whole stop/join sequence.
    const CHILD: &str = "LVL_TEST_STOP_CHILD";
    let temp = Temp::new();
    if std::env::var_os(CHILD).is_none() {
        let log = temp.path().join("decoder.log");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "libvlc_stop_and_reopen_while_decoding",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap();
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if start.elapsed() > Duration::from_secs(90) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out while stopping or reopening LibVLC");
            }
            thread::sleep(Duration::from_millis(25));
        };
        let bytes = fs::read(log).unwrap();
        let stderr = String::from_utf8_lossy(&bytes);
        assert!(status.success(), "{status}: {stderr}");
        assert!(
            !stderr.contains("get_buffer() failed")
                && !stderr.contains("avcodec_send_packet critical error"),
            "{stderr}"
        );
        eprintln!("12 stops during playback or pause, no decoder buffer/packet failures");
        return;
    }

    let path = temp.path().join("Стоп.mkv");
    generate_video(&path, "testsrc2=size=960x540:rate=16:duration=12");
    let before = fs::read(&path).unwrap();
    for _ in 0..3 {
        let mut player = VlcPlayer::new().unwrap();
        for i in 0..4 {
            player.open_file(&path, i * 500).unwrap();
            let start = Instant::now();
            while player.take_frame().is_none() {
                assert!(
                    start.elapsed() < Duration::from_secs(12) && player.state() != State::Failed
                );
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(150 + i as u64 * 32));
            assert_eq!(player.state(), State::Playing);
            if i == 2 {
                player.toggle_pause();
                while player.state() != State::Paused {
                    assert!(start.elapsed() < Duration::from_secs(15));
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        drop(player);
    }
    assert_eq!(before, fs::read(path).unwrap());
}

#[test]
fn libvlc_local_video_long_unicode_path_pause_seek_end_and_read_only() {
    use local_video_library::player::{State, VlcPlayer, resolve_video};
    let temp = Temp::new();
    let mut folder = temp.path().to_path_buf();
    for _ in 0..15 {
        folder.push("Вложенный каталог");
    }
    fs::create_dir_all(&folder).unwrap();
    let name = "Видео 100% # ' (1).mp4";
    let path = folder.join(name);
    fixture(&path, false);
    let rel = path
        .strip_prefix(temp.path())
        .unwrap()
        .to_str()
        .unwrap()
        .replace('\\', "/");
    assert!(rel.chars().count() > 260);
    assert!(resolve_video(temp.path(), "../x.mp4").is_err());
    let resolved = resolve_video(temp.path(), &rel).unwrap();
    let before = fs::read(&path).unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    let mut player = VlcPlayer::new().unwrap();
    let renamed = folder.join("Ложный контейнер.mp4");
    fs::write(&renamed, b"#EXTM3U\nother.mp4\n").unwrap();
    assert!(player.open_file(&renamed, 0).is_err());
    player.open_file(&resolved, 500).unwrap();
    let start = Instant::now();
    loop {
        if let Some(frame) = player.take_frame() {
            assert_eq!(frame.width(), 480);
            assert!(frame.height() >= 270);
            assert!(
                frame
                    .as_bytes()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] > 100 && p[3] == 255)
            );
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(12) && player.state() != State::Failed,
            "no frames, {:?}",
            player.state()
        );
        thread::sleep(Duration::from_millis(12));
    }
    player.toggle_pause();
    let wait = |p: &VlcPlayer, expected: State| {
        let start = Instant::now();
        while p.state() != expected {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "expected {expected:?}, saw {:?}",
                p.state()
            );
            thread::sleep(Duration::from_millis(15));
        }
    };
    wait(&player, State::Paused);
    player.seek_ms(1450);
    let start = Instant::now();
    while (player.position_ms() - 1450).abs() > 100 {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "seek to 1450 ms, got {}",
            player.position_ms()
        );
        thread::sleep(Duration::from_millis(15));
    }
    for rate in [0.25, 1.0, 2.25, 2.5, 2.75, 3.0, 1.5] {
        assert!(player.set_rate(rate));
        assert!((player.rate() - rate).abs() < 0.01);
    }
    assert!(!player.set_rate(0.0));
    assert!(!player.set_rate(10.));
    assert!(!player.set_audio_track(100_000));
    assert!(!player.set_subtitle_track(100_000));
    player.toggle_pause();
    wait(&player, State::Ended);
    drop(player);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
}

#[test]
fn acceptance_large_scan_keeps_cached_video_and_pages_all_3072_paths() {
    use local_video_library::{db::Sort, scanner::scan_directory};

    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    let path = |i: usize| source.join(format!("Клип {i:04}.mp4"));
    fixture(&path(0), false);
    let first = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&first, Phase::Idle);
    first.shutdown();
    assert_eq!(first.state().generated, 1);
    let saved = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    db.save_position(saved.id, 830).unwrap();
    let jpg = paths.thumbs.join(saved.thumb_path.unwrap());
    let modified = jpg.metadata().unwrap().modified().unwrap();

    // Four independent fixtures keep the number of hard links per file
    // below the NTFS limit. Each path is a separate card in the library.
    for i in 1..3072 {
        if i % 768 == 0 {
            fs::copy(path(0), path(i)).unwrap();
        } else {
            fs::hard_link(path(i - i % 768), path(i)).unwrap();
        }
    }
    let scan = scan_directory(&source, &db).unwrap();
    assert_eq!(scan.matched, 3072);
    assert_eq!(scan.skipped, 0);
    let counts = db.queue_counts().unwrap();
    assert_eq!((counts.done, counts.pending, counts.failed), (1, 3071, 0));
    let pending = db.next_pending_job().unwrap().unwrap().video_id;
    drop(db);
    let db = Db::open(&paths.db).unwrap();
    let mut query = FeedQuery {
        sort: Sort::Title,
        ..Default::default()
    };
    assert_eq!(db.count_feed(&query).unwrap(), 3072);
    for page in 0..31 {
        query.offset = page * 100;
        let cards = db.query_feed(&query).unwrap();
        assert_eq!(cards.len(), if page == 30 { 72 } else { 100 });
        for (i, card) in cards.iter().enumerate() {
            let number = page as usize * 100 + i;
            assert_eq!(card.rel_path, format!("Клип {number:04}.mp4"));
        }
    }
    query.offset = 0;
    query.search = "2986".into();
    let found = db.query_feed(&query).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].title, "Клип 2986");
    assert_eq!(db.next_pending_job().unwrap().unwrap().video_id, pending);
    assert_eq!(db.queue_counts().unwrap(), counts);
    assert_eq!(db.position(saved.id).unwrap(), Some(830));
    assert_eq!(jpg.metadata().unwrap().modified().unwrap(), modified);
}

#[test]
fn acceptance_disconnected_root_preserves_real_thumbnail_and_resume_on_restart() {
    use local_video_library::volume::SavedLibraryRoot;
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    fixture(&source.join("Просмотр.mp4"), false);
    let run = || {
        let worker = IndexerController::start(paths.clone(), tools()).unwrap();
        wait_phase(&worker, Phase::Idle);
        let state = worker.state();
        worker.shutdown();
        (state.generated, state.failed)
    };
    assert_eq!(run(), (1, 0));
    let card = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    db.save_position(card.id, 1_103).unwrap();
    let thumb = paths.thumbs.join(card.thumb_path.unwrap());
    let before = fs::read(&thumb).unwrap();
    let modified = thumb.metadata().unwrap().modified().unwrap();
    let saved = db.library_root().unwrap().unwrap();
    let wrong = SavedLibraryRoot {
        volume_serial: saved.volume_serial ^ 1,
        ..saved.clone()
    };
    assert_eq!(resolve_root_path(&wrong), VolumeStatus::Disconnected);
    assert!(db.save_library_root(&wrong).is_err());
    drop(db);
    let db = Db::open(&paths.db).unwrap();
    assert_eq!(db.library_root().unwrap().as_ref(), Some(&saved));
    assert_eq!(resolve_root_path(&saved), VolumeStatus::Available(source));
    assert_eq!(run(), (0, 0));
    assert_eq!(db.position(card.id).unwrap(), Some(1_103));
    assert_eq!(fs::read(&thumb).unwrap(), before);
    assert_eq!(thumb.metadata().unwrap().modified().unwrap(), modified);
    assert_eq!(db.queue_counts().unwrap().pending, 0);
}

#[test]
fn restart_shows_catalog_while_checking_additions_and_resuming_previews() {
    let tmp = Temp::new();
    let (source, paths, db) = new_library(&tmp);
    fixture(&source.join("Один.mp4"), false);
    local_video_library::scanner::scan_directory(&source, &db).unwrap();
    let id = db.next_pending_job().unwrap().unwrap().video_id;
    db.save_position(id, 400).unwrap();
    fixture(&source.join("Два.mp4"), false);
    db.set_user_paused(true).unwrap();
    let worker = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&worker, Phase::Paused);
    assert_eq!(worker.state().scanned, 0);
    assert!(db.snapshot_ready().unwrap());
    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 1);
    worker.resume_user();
    wait_phase(&worker, Phase::Idle);
    assert_eq!(worker.state().scanned, 2);
    assert_eq!(worker.state().generated, 2);
    fixture(&source.join("Три.mp4"), false);
    worker.request_scan();
    wait_phase(&worker, Phase::Idle);
    assert_eq!(worker.state().scanned, 3);
    assert_eq!(worker.state().generated, 1);
    assert_eq!(db.queue_counts().unwrap().done, 3);
    assert_eq!(db.position(id).unwrap(), Some(400));
    worker.shutdown();
    let resumed = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&resumed, Phase::Idle);
    assert_eq!((resumed.state().scanned, resumed.state().generated), (3, 0));
}

#[test]
fn hover_video_is_small_silent_and_does_not_save_history() {
    use local_video_library::player::{State, VlcPlayer};
    let temp = Temp::new();
    let (source, _, db) = new_library(&temp);
    let path = source.join("Карточка.mp4");
    fs::write(&path, include_bytes!("fixtures/tones.mp4")).unwrap();
    local_video_library::scanner::scan_directory(&source, &db).unwrap();
    let id = db.next_pending_job().unwrap().unwrap().video_id;
    let mut p = VlcPlayer::new_preview().unwrap();
    p.open_file(&path.canonicalize().unwrap(), 0).unwrap();
    let begin = Instant::now();
    let mut frames = 0;
    while frames < 2 {
        if let Some(frame) = p.take_frame() {
            assert!(frame.width() <= 320 && frame.height() <= 320);
            frames += 1;
        }
        assert!(begin.elapsed() < Duration::from_secs(8) && p.state() != State::Failed);
        thread::sleep(Duration::from_millis(12));
    }
    assert_eq!(p.audio_track(), -1);
    let large = source.join("720.mp4");
    generate_video(&large, "testsrc2=size=1280x720:rate=5:duration=1");
    // VLC's vmem callbacks receive coded dimensions, which may contain
    // alignment rows. Compare with the real full-size decoder on this OS.
    let dimensions = |mut player: VlcPlayer| {
        player.open_file(&large.canonicalize().unwrap(), 0).unwrap();
        let start = Instant::now();
        loop {
            if let Some(frame) = player.take_frame() {
                break (frame.width(), frame.height());
            }
            assert!(start.elapsed() < Duration::from_secs(8) && player.state() != State::Failed);
            thread::sleep(Duration::from_millis(12));
        }
    };
    let (w, h) = dimensions(p);
    let (full_w, full_h) = dimensions(VlcPlayer::new().unwrap());
    assert_eq!(w, 320);
    assert_eq!(h, (full_h * w / full_w) & !1);
    assert_eq!(db.position(id).unwrap(), None);
}

#[test]
fn file_commands_during_scan_discard_old_paths_before_publishing() {
    use local_video_library::scanner::{files::LibraryFiles, scan_directory, worker::IndexEvent};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    fs::write(
        source.join("before.mp4"),
        include_bytes!("fixtures/tones.mp4"),
    )
    .unwrap();
    scan_directory(&source, &db).unwrap();
    let original = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    let saved = db.library_root().unwrap().unwrap();
    let (send, recv) = mpsc::channel();
    let release = Arc::new(AtomicBool::new(false));
    let go = release.clone();
    let ctrl = IndexerController::start_notifying(paths.clone(), tools(), move |event| {
        if matches!(event, IndexEvent::Progress(1)) && !go.load(Ordering::Acquire) {
            send.send(()).unwrap();
            let start = Instant::now();
            while !go.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
        }
    })
    .unwrap();
    recv.recv_timeout(Duration::from_secs(10)).unwrap();
    ctrl.pause_user();
    release.store(true, Ordering::Release);
    wait_phase(&ctrl, Phase::Paused);
    assert!(ctrl.pause_for_playback(Duration::from_secs(2)));
    let files = LibraryFiles::open(&db, &saved, &paths.data).unwrap();
    files.rename(&original, "after").unwrap();
    ctrl.files_changed();
    ctrl.set_player_active(false);
    assert!(ctrl.state().user_paused);
    ctrl.resume_user();
    wait_phase(&ctrl, Phase::Idle);
    let rows = db.query_feed(&FeedQuery::default()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, original.id);
    assert_eq!(rows[0].rel_path, "after.mp4");
    assert_eq!(rows[0].status, "done");
    ctrl.shutdown();
}

#[test]
fn download_import_adds_one_video_and_respects_user_pause() {
    use local_video_library::scanner::files::LibraryFiles;
    let temp = Temp::new();
    let (source, paths, db) = new_library(&temp);
    let work = temp.path().join("Загрузка");
    fs::create_dir(&work).unwrap();
    let worker = IndexerController::start(paths.clone(), tools()).unwrap();
    wait_phase(&worker, Phase::Idle);
    worker.pause_user();
    wait_phase(&worker, Phase::Paused);
    let saved = db.library_root().unwrap().unwrap();
    let files = LibraryFiles::open(&db, &saved, &paths.data).unwrap();
    fs::write(
        work.join("part-1.bin"),
        include_bytes!("fixtures/tones.mp4"),
    )
    .unwrap();
    let existing = work.join("ready.mp4");
    fs::write(&existing, b"preserve").unwrap();
    let video = worker
        .import_slot()
        .assemble(&tools(), &work, &|| false, &|_| {})
        .unwrap();
    let scratch_file = video.path().to_owned();
    assert_eq!(fs::read(&existing).unwrap(), b"preserve");
    let pending = files
        .destination("")
        .unwrap()
        .stage(video, "Ролик", &|| false)
        .unwrap();
    assert!(!scratch_file.exists());
    let (rel, id) = files.publish_download(pending).unwrap();
    assert!(source.join(rel).is_file());
    worker.imported(id.unwrap());
    assert_eq!(worker.state().phase, Phase::Paused);
    assert_eq!(db.queue_counts().unwrap().pending, 1);
    // This file would appear if scheduling an imported item rescanned the drive.
    fs::write(
        source.join("later.mp4"),
        include_bytes!("fixtures/tones.mp4"),
    )
    .unwrap();
    worker.resume_user();
    wait_phase(&worker, Phase::Idle);
    let counts = db.queue_counts().unwrap();
    assert_eq!((counts.done, counts.pending, counts.failed), (1, 0, 0));
    assert!(
        db.video_card(id.unwrap())
            .unwrap()
            .unwrap()
            .thumb_path
            .is_some()
    );
    worker.shutdown();
}

#[test]
fn download_rejects_playlists_audio_only_and_cancelled_imports() {
    use local_video_library::scanner::media_tools::prepare_download;
    let temp = Temp::new();
    let input = temp.path().join("part-1.bin");
    fs::write(&input, b"#EXTM3U\nhttps://example.com/movie.ts").unwrap();
    assert!(prepare_download(&tools(), temp.path(), &|| false).is_err());
    fs::write(&input, include_bytes!("fixtures/tones.mp4")).unwrap();
    let err = prepare_download(&tools(), temp.path(), &|| true).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    let audio = temp.path().join("part-2.bin");
    let status = Command::new(tools().ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-threads",
            "1",
            "-i",
        ])
        .args([&input])
        .args(["-vn", "-c", "copy", "-f", "mp4", "-n"])
        .args([&audio])
        .status()
        .unwrap();
    assert!(status.success());
    let ready = prepare_download(&tools(), temp.path(), &|| false).unwrap();
    let data = Command::new(tools().ffprobe)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-threads",
            "1",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
        ])
        .args([ready])
        .output()
        .unwrap();
    let streams = String::from_utf8_lossy(&data.stdout);
    assert!(data.status.success() && streams.contains("audio") && streams.contains("video"));
    let other = Temp::new();
    fs::copy(audio, other.path().join("part-1.bin")).unwrap();
    assert!(prepare_download(&tools(), other.path(), &|| false).is_err());
}

#[test]
fn download_assembly_waits_for_playback_without_losing_manual_pause() {
    let tmp = Temp::new();
    let (_, paths, _db) = new_library(&tmp);
    let worker = IndexerController::start(paths, tools()).unwrap();
    wait_phase(&worker, Phase::Idle);
    worker.pause_user();
    assert!(worker.pause_for_playback(Duration::from_secs(2)));
    let work = tmp.path().join("download");
    fs::create_dir(&work).unwrap();
    fs::write(
        work.join("part-1.bin"),
        include_bytes!("fixtures/tones.mp4"),
    )
    .unwrap();
    let slot = worker.import_slot();
    let (tx, rx) = std::sync::mpsc::channel();
    let task = thread::spawn(move || {
        slot.assemble(&tools(), &work, &|| false, &|waiting| {
            tx.send(waiting).unwrap()
        })
    });
    assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    worker.set_player_active(false);
    assert!(!rx.recv_timeout(Duration::from_secs(2)).unwrap());
    assert!(task.join().unwrap().unwrap().path().is_file());
    assert!(worker.state().user_paused);
    assert_eq!(worker.state().phase, Phase::Paused);
    worker.shutdown();
}
