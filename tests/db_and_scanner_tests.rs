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

#[test]
fn feed_pagination_and_folders() {
    use local_video_library::db::Sort;
    use std::collections::BTreeSet;
    let temp = Temp::new();
    let file = temp.path().join("feed.sqlite");
    let db = Db::open(&file).unwrap();
    let conn = Connection::open(&file).unwrap();
    for index in 0..2500 {
        let folder = match index % 5 {
            0 => "Проекты/Лето/Крым",
            1 => "Проекты/Зима",
            2 => "Проекты/Лето",
            3 => "Проекты_100%/Море",
            _ => "Архив",
        };
        let title = format!("Видео {:04}", (index * 37) % 2500);
        let id = db
            .upsert_scanned_file(&format!("{folder}/{title}.mp4"), 100, 55)
            .unwrap();
        conn.execute(
            "UPDATE videos SET added_at=?1 WHERE id=?2",
            params![index / 3, id],
        )
        .unwrap();
    }
    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 2500);
    for sort in [Sort::Added, Sort::Title] {
        let mut ids = BTreeSet::new();
        let mut previous = (i64::MAX, i64::MAX);
        for page in 0..25 {
            let cards = db
                .query_feed(&FeedQuery {
                    sort,
                    offset: page * 100,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(cards.len(), 100);
            for (i, c) in cards.iter().enumerate() {
                assert!(ids.insert(c.id));
                match sort {
                    Sort::Added => assert!((c.added_at, c.id) < previous),
                    Sort::Title => {
                        assert_eq!(c.title, format!("Видео {:04}", page as usize * 100 + i))
                    }
                }
                previous = (c.added_at, c.id);
            }
        }
        assert_eq!(ids.len(), 2500);
        assert!(
            db.query_feed(&FeedQuery {
                sort,
                offset: 2500,
                ..Default::default()
            })
            .unwrap()
            .is_empty()
        );
    }
    let folders = db.child_folders("", "").unwrap();
    let names: Vec<_> = folders.iter().map(|d| (d.name.as_str(), d.count)).collect();
    assert_eq!(
        names,
        [("Архив", 500), ("Проекты", 1500), ("Проекты_100%", 500)]
    );
    let sub = db.child_folders("Проекты", "").unwrap();
    assert_eq!(sub.len(), 2);
    assert_eq!(sub[1].name, "Лето");
    assert_eq!(sub[1].count, 1000);
    assert_eq!(
        db.child_folders("Проекты/Лето", "").unwrap()[0].name,
        "Крым"
    );
    assert_eq!(
        db.child_folders("Проекты_100%", "").unwrap()[0].name,
        "Море"
    );
    assert!(db.child_folders("Проекты", "_").unwrap().is_empty());
    let direct = FeedQuery {
        rel_dir: Some("Проекты/Лето".into()),
        ..Default::default()
    };
    assert_eq!(db.count_feed(&direct).unwrap(), 500);
    assert!(
        db.query_feed(&direct)
            .unwrap()
            .iter()
            .all(|v| v.rel_dir == "Проекты/Лето")
    );
}

#[test]
fn continue_feed_excludes_finished_and_unstarted_and_searches_titles() {
    let tmp = Temp::new();
    let db = Db::open(&tmp.path().join("progress.sqlite")).unwrap();
    for (name, position) in [
        ("Ноль", 0),
        ("Ещё", 50),
        ("Просмотрено", 100),
        ("Середина", 25),
    ] {
        let id = db
            .upsert_scanned_file(&format!("Папка/{name}.mp4"), 5, 0)
            .unwrap();
        let job = db.next_pending_job().unwrap().unwrap();
        db.finish_job(&job, 100, &format!("{id}.jpg")).unwrap();
        db.save_position(id, position).unwrap();
    }
    let mut q = FeedQuery {
        continuing: true,
        ..Default::default()
    };
    assert_eq!(db.count_feed(&q).unwrap(), 2);
    let list = db.query_feed(&q).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].title, "Середина");
    assert_eq!(list[0].position_ms, Some(25));
    q.search = "ЕЩЁ".into();
    assert_eq!(db.count_feed(&q).unwrap(), 1);
    let id = db.query_feed(&q).unwrap()[0].id;
    assert_eq!(db.video_card(id).unwrap().unwrap().title, "Ещё");
}

#[test]
fn playback_and_next_video() {
    let dir = Temp::new();
    let file = dir.path().join("playback.sqlite");
    let db = Db::open(&file).unwrap();
    let add = |path: &str| db.upsert_scanned_file(path, 1, 1).unwrap();
    let z = add("Сезон '1%_/финал.mkv");
    let b = add("Сезон '1%_/Вторая.mp4");
    let c = add("Сезон '1%_/вторая.avi");
    let a = add("Сезон '1%_/введение.mov");
    let alone = add("Сезон '1%_/Вложенная/вводная.ts");
    add("Сезон '122/Версия.mp4");
    let at_root = add("Начало.webm");
    let after = add("Фильм.mkv");
    assert_eq!(db.next_video_in_folder(a).unwrap(), Some(b));
    assert_eq!(db.next_video_in_folder(b).unwrap(), Some(c));
    assert_eq!(db.next_video_in_folder(c).unwrap(), Some(z));
    assert_eq!(db.next_video_in_folder(z).unwrap(), None);
    assert_eq!(db.next_video_in_folder(alone).unwrap(), None);
    assert_eq!(db.next_video_in_folder(at_root).unwrap(), Some(after));
    assert_eq!(db.next_video_in_folder(-1).unwrap(), None);
    db.save_position(a, 9_123).unwrap();
    db.save_position(b, 2_456).unwrap();
    drop(db);
    let db = Db::open(&file).unwrap();
    assert_eq!(db.position(a).unwrap(), Some(9_123));
    db.clear_position(a).unwrap();
    assert_eq!(db.position(a).unwrap(), None);
    assert_eq!(db.position(b).unwrap(), Some(2_456));
    assert_eq!(
        db.count_feed(&FeedQuery {
            continuing: true,
            ..Default::default()
        })
        .unwrap(),
        1
    );
}
