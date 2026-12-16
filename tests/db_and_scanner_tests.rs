mod common;
use common::Temp;
use local_video_library::db::{Db, FeedQuery};
use rusqlite::{Connection, params};

#[test]
fn schema_migration_wal_and_parameter_binding() {
    let dir = Temp::new();
    let path = dir.path().join("library.sqlite");
    let db = Db::open(&path).unwrap();
    let c = Connection::open(&path).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode", params![], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    for name in [
        "library_root",
        "videos",
        "playback_progress",
        "idx_videos_rel_dir",
        "idx_videos_added_at",
        "idx_videos_title",
        "idx_videos_status",
    ] {
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name=?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{name}");
    }
    assert!(db.save_position(999, 100).is_err());
    let id = db
        .upsert_scanned_file("Кино/Алиса '100%_A'.mp4", 120, 1)
        .unwrap();
    db.upsert_scanned_file("Кино/Алиса '100abcXA'.mp4", 100, 2)
        .unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    for phrase in ["'100%_", "%", "_", "алиса '100%_a'"] {
        let rows = db
            .query_feed(&FeedQuery {
                search: phrase.to_string(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
    }
    assert!(
        db.query_feed(&FeedQuery {
            search: "' OR 1=1 --".into(),
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
    assert_eq!(db.query_feed(&FeedQuery::default()).unwrap().len(), 2);
}

#[test]
fn changed_files_only_and_stale_results_are_rejected() {
    let temp = Temp::new();
    let path = temp.path().join("db.sqlite");
    let db = Db::open(&path).unwrap();
    let id = db.upsert_scanned_file("А/Б.mp4", 12, 40).unwrap();
    db.save_position(id, 400).unwrap();
    let job = db.next_pending_job().unwrap().unwrap();
    assert!(db.finish_job(&job, 1200, "1.jpg").unwrap());
    assert_eq!(db.upsert_scanned_file("А/Б.mp4", 12, 40).unwrap(), id);
    assert!(db.next_pending_job().unwrap().is_none());
    let first = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    assert_eq!(first.status, "done");
    assert_eq!(first.thumb_path.as_deref(), Some("1.jpg"));
    assert_eq!(db.upsert_scanned_file("А/Б.mp4", 13, 40).unwrap(), id);
    assert!(!db.finish_job(&job, 1234, "old.jpg").unwrap());
    let pending = db.query_feed(&FeedQuery::default()).unwrap().remove(0);
    assert_eq!(pending.status, "pending");
    assert!(pending.thumb_path.is_none());
    assert_eq!(first.added_at, pending.added_at);
    let job = db.next_pending_job().unwrap().unwrap();
    db.fail_job(&job, "bad").unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    db.upsert_scanned_file("А/Б.mp4", 13, 40).unwrap();
    assert!(db.next_pending_job().unwrap().is_none());
    assert_eq!(db.position(id).unwrap(), Some(400));
    db.upsert_scanned_file("А/Б.mp4", 13, 41).unwrap();
    assert_eq!(db.next_pending_job().unwrap().unwrap().video_id, id);
}

use local_video_library::scanner::{ALLOWED_EXTENSIONS, scan_directory};
use std::fs;

#[test]
fn scanner_matches_only_nine_extensions_and_distinct_hardlink_names() {
    let dir = Temp::new();
    let root = dir.path().join("source");
    let nested = root.join("Фильмы");
    fs::create_dir_all(&nested).unwrap();
    for suffix in [
        "mp4", "MKV", "avi", "MoV", "webm", "wmv", "flv", "m4v", "ts", "txt", "m3u", "pls", "xspf",
        "exe", "mp4.exe",
    ] {
        fs::write(nested.join(format!("Иван.{suffix}")), b"file").unwrap();
    }
    fs::hard_link(nested.join("Иван.mp4"), root.join("copy.MP4")).unwrap();
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    assert_eq!(ALLOWED_EXTENSIONS.len(), 9);
    assert_eq!(scan_directory(&root, &db).unwrap().matched, 10);
    assert_eq!(db.queue_counts().unwrap().pending, 10);
    assert_eq!(
        db.query_feed(&FeedQuery {
            rel_dir: Some("Фильмы".into()),
            ..Default::default()
        })
        .unwrap()
        .len(),
        9
    );
    assert!(db.upsert_scanned_file("../other.mp4", 0, 0).is_err());
    assert!(db.upsert_scanned_file("/absolute/video.mp4", 0, 0).is_err());
}

#[test]
fn scanner_ignores_symlink_files_escapes_and_cycles() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_file, symlink as symlink_dir};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let dir = Temp::new();
    let root = dir.path().join("library");
    fs::create_dir_all(root.join("inside")).unwrap();
    fs::write(root.join("inside/regular.MKV"), b"test").unwrap();
    fs::write(dir.path().join("outside.mp4"), b"private").unwrap();
    symlink_dir(dir.path(), root.join("outside")).unwrap();
    symlink_file(dir.path().join("outside.mp4"), root.join("file.mp4")).unwrap();
    symlink_dir(&root, root.join("inside/loop")).unwrap();
    assert!(
        root.join("outside")
            .symlink_metadata()
            .unwrap()
            .is_symlink()
    );
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    assert_eq!(scan_directory(&root, &db).unwrap().matched, 1);
    assert_eq!(
        db.next_pending_job().unwrap().unwrap().rel_path,
        "inside/regular.MKV"
    );
}

#[test]
fn unsafe_database_links_are_rejected_before_an_sqlite_write() {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let temp = Temp::new();
        let db_path = temp.path().join("db.sqlite");
        let file = temp.path().join("source.mp4");
        fs::write(&file, b"read only").unwrap();
        fs::hard_link(&file, temp.path().join(format!("db.sqlite{suffix}"))).unwrap();
        assert!(Db::open(&db_path).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"read only");
    }
}
