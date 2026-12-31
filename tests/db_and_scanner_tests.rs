mod common;
use common::Temp;
use local_video_library::db::{Db, FeedQuery};
use rusqlite::{Connection, params};

#[test]
fn following_catalog_is_paged_and_matches_the_player_order() {
    let dir = Temp::new();
    let db = Db::open(&dir.path().join("catalog.sqlite")).unwrap();
    let ids: Vec<_> = (0..206)
        .rev()
        .map(|n| {
            db.upsert_scanned_file(&format!("Кино/Серия {n}.mkv"), 8, 11)
                .unwrap()
        })
        .rev()
        .collect();
    db.upsert_scanned_file("Другое/Серия 3.mkv", 8, 11).unwrap();
    db.upsert_scanned_file("Кино/Ещё/Серия 4.mkv", 8, 11)
        .unwrap();
    db.save_position(ids[4], 1500).unwrap();
    assert_eq!(db.following_count(ids[2]).unwrap(), 203);
    let mut list = Vec::new();
    for offset in [0, 100, 200] {
        let page = db.following_page(ids[2], offset, 100).unwrap();
        assert!(page.len() <= 100);
        if offset == 0 {
            assert_eq!(page[1].position_ms, Some(1500));
        }
        list.extend(page.into_iter().map(|v| v.id));
    }
    assert_eq!(list, ids[3..]);
    assert!(db.following_page(ids[205], 0, 100).unwrap().is_empty());
    assert_eq!(db.following_count(-1).unwrap(), 0);
}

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
        "idx_listed_dir_added",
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
fn sparse_search_hint_keeps_order_literal_filters_and_page_boundaries() {
    let dir = Temp::new();
    let path = dir.path().join("library.sqlite");
    let db = Db::open(&path).unwrap();
    let mut ids = Vec::new();
    for i in 0..103 {
        let name = format!("А/Серия_%' {i:03}.mp4");
        ids.push(db.upsert_scanned_file(&name, 12, 456).unwrap());
    }
    db.upsert_scanned_file("А/Серия-X' 104.mp4", 12, 456)
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute("UPDATE videos SET listed=0 WHERE id=?1", params![ids[1]])
        .unwrap();
    db.save_position(ids[0], 200).unwrap();
    for offset in [0, 100, 102] {
        let q = FeedQuery {
            search: "сЕрИя_%'".into(),
            offset,
            ..Default::default()
        };
        assert_eq!(db.count_feed(&q).unwrap(), 102);
        // The size hint can become stale between publication and a page request.
        let rows = db.query_feed_page(&q, 2).unwrap();
        let normal = db.query_feed(&q).unwrap();
        let identity = |card: &local_video_library::db::VideoCard| (card.id, card.position_ms);
        assert!(rows.iter().map(identity).eq(normal.iter().map(identity)));
    }
}

#[test]
fn folder_ranges_are_literal_and_history_survives_the_index_upgrade() {
    use local_video_library::db::Sort;
    let temp = Temp::new();
    let path = temp.path().join("library.sqlite");
    let db = Db::open(&path).unwrap();
    let name = "Ёж_%'";
    let child = format!("{name}/Кино");
    let mut ids = Vec::new();
    for folder in ["", name, &child, "Ёж_%'0/Другая", "Ёж_X/Мимо"] {
        let rel = if folder.is_empty() {
            "Тест_%'.mp4".into()
        } else {
            format!("{folder}/Тест_%'.mp4")
        };
        let id = db.upsert_scanned_file(&rel, 1, 1).unwrap();
        db.save_position(id, 100).unwrap();
        ids.push(id);
    }
    drop(db);
    // A previous version 2 database has the same tables but lacks the new index.
    let conn = Connection::open(&path).unwrap();
    conn.execute("DROP INDEX IF EXISTS idx_listed_dir_added", params![])
        .unwrap();
    conn.execute("UPDATE videos SET listed=0 WHERE id=?1", params![ids[1]])
        .unwrap();
    drop(conn);
    let db = Db::open(&path).unwrap();
    let folders = db.child_folders(name, "_%'").unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!((&*folders[0].name, folders[0].count), ("Кино", 1));
    for sort in [Sort::Added, Sort::Title, Sort::Shortest, Sort::Longest] {
        for continuing in [false, true] {
            for (i, folder) in ["", name, &child].iter().enumerate() {
                let query = FeedQuery {
                    search: "тест_%'".into(),
                    rel_dir: Some((*folder).into()),
                    sort,
                    continuing,
                    ..Default::default()
                };
                let cards = db.query_feed(&query).unwrap();
                let expected = u32::from(i != 1 || continuing);
                assert_eq!(db.count_feed(&query).unwrap(), expected);
                assert_eq!(cards.len(), expected as usize);
                if expected == 1 {
                    assert_eq!(cards[0].id, ids[i]);
                }
            }
        }
    }
    assert_eq!(db.position(ids[1]).unwrap(), Some(100));
    let conn = Connection::open(&path).unwrap();
    assert!(
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            params!["idx_listed_dir_added"],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
}

#[test]
fn duration_sort_orders_milliseconds_and_keeps_unknowns_last() {
    use local_video_library::db::Sort;
    let temp = Temp::new();
    let path = temp.path().join("duration.sqlite");
    let db = Db::open(&path).unwrap();
    let mut ids = Vec::new();
    for (folder, title, millis) in [
        ("A", "A", Some(0)),
        ("A", "B", Some(2_001)),
        ("C", "C", Some(7_200_000)),
        ("A", "D", Some(2_000)),
        ("A", "E", Some(2_001)),
        ("A", "F", None),
        ("A", "G", None),
    ] {
        let id = db
            .upsert_scanned_file(&format!("{folder}/Клип_{title}.mp4"), 7, 8)
            .unwrap();
        let job = db.next_pending_job().unwrap().unwrap();
        assert_eq!(job.video_id, id);
        if let Some(duration) = millis {
            db.finish_job(&job, duration, &format!("{id}.jpg")).unwrap();
        } else if title == "F" {
            db.fail_job(&job, "broken").unwrap();
        }
        db.save_position(id, 100).unwrap();
        ids.push(id);
    }
    let read = |q: &FeedQuery| {
        db.query_feed(q)
            .unwrap()
            .into_iter()
            .map(|c| ids.iter().position(|&id| id == c.id).unwrap())
            .collect::<Vec<_>>()
    };
    for (sort, order) in [
        (Sort::Shortest, vec![3, 1, 4, 2, 0, 5, 6]),
        (Sort::Longest, vec![2, 4, 1, 3, 6, 5, 0]),
    ] {
        for continuing in [false, true] {
            let mut query = FeedQuery {
                sort,
                continuing,
                search: "клип_".into(),
                ..Default::default()
            };
            assert_eq!(read(&query), order);
            query.rel_dir = Some("A".into());
            assert_eq!(
                read(&query),
                order
                    .iter()
                    .copied()
                    .filter(|n| *n != 2)
                    .collect::<Vec<_>>()
            );
            assert_eq!(db.count_feed(&query).unwrap(), 6);
        }
    }
    let job = db.next_pending_job().unwrap().unwrap();
    db.finish_job(&job, 500, "7.jpg").unwrap();
    assert_eq!(
        read(&FeedQuery {
            sort: Sort::Shortest,
            ..Default::default()
        })[0],
        6
    );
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
fn scanner_filters_source_code_and_system_metadata_without_hiding_user_movies() {
    let temp = Temp::new();
    let root = temp.path().join("media");
    for dir in [
        "node_modules/src",
        ".git/objects",
        "$RECYCLE.BIN",
        "System Volume Information",
        ".Spotlight-V100",
        ".Trashes",
        "tests",
        "Кино/Windows",
        "Кино/System",
        "Кино/Application Support",
        "Кино/Downloads",
        "Кино/node_modules2",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("clip.mp4"), b"broken").unwrap();
    }
    fs::write(root.join("tests/.nomedia"), b"").unwrap();
    fs::write(
        root.join("source.ts"),
        "export const title: string = 'Кино';",
    )
    .unwrap();
    fs::write(root.join("index.d.ts"), "declare function play(): void;").unwrap();
    for packet in [188, 192, 204] {
        let mut bytes = vec![0; packet * 5];
        for chunk in bytes.chunks_mut(packet) {
            chunk[if packet == 192 { 4 } else { 0 }] = 0x47;
        }
        fs::write(root.join(format!("stream-{packet}.TS")), bytes).unwrap();
    }
    let db = Db::open(&temp.path().join("db.sqlite")).unwrap();
    assert_eq!(scan_directory(&root, &db).unwrap().matched, 8);
    let rows = db.query_feed(&FeedQuery::default()).unwrap();
    assert_eq!(rows.len(), 8);
    assert!(
        rows.iter()
            .all(|v| v.rel_path.starts_with("Кино/") || v.rel_path.starts_with("stream-"))
    );
}

#[test]
fn completed_scan_reconciles_old_queue_and_keeps_history_and_thumbnail_identity() {
    let temp = Temp::new();
    let dir = temp.path().join("media");
    fs::create_dir_all(dir.join("fixtures")).unwrap();
    fs::write(dir.join("fixtures/watch.mp4"), b"video").unwrap();
    let db = Db::open(&temp.path().join("db.sqlite")).unwrap();
    scan_directory(&dir, &db).unwrap();
    let job = db.next_pending_job().unwrap().unwrap();
    db.finish_job(&job, 5000, "1.jpg").unwrap();
    db.save_position(job.video_id, 1250).unwrap();
    db.upsert_scanned_file("node_modules/t.ts", 4, 1).unwrap();
    db.upsert_scanned_file("missing/old.mp4", 4, 1).unwrap();
    let marker = dir.join("fixtures/.nomedia");
    fs::write(&marker, b"").unwrap();
    assert_eq!(scan_directory(&dir, &db).unwrap().matched, 0);
    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 0);
    assert!(db.next_pending_job().unwrap().is_none());
    assert!(db.child_folders("", "").unwrap().is_empty());
    assert_eq!(db.position(job.video_id).unwrap(), Some(1250));
    let history = FeedQuery {
        continuing: true,
        ..FeedQuery::default()
    };
    assert_eq!(db.count_feed(&history).unwrap(), 1);
    assert_eq!(db.query_feed(&history).unwrap()[0].id, job.video_id);
    fs::remove_file(marker).unwrap();
    scan_directory(&dir, &db).unwrap();
    assert_eq!(db.queue_counts().unwrap().done, 1);
    let card = db.video_card(job.video_id).unwrap().unwrap();
    assert_eq!(card.thumb_path.as_deref(), Some("1.jpg"));
    assert_eq!(card.position_ms, Some(1250));
}

#[test]
fn scanner_matches_supported_extensions_and_distinct_hardlink_names() {
    let dir = Temp::new();
    let root = dir.path().join("source");
    let nested = root.join("Фильмы");
    fs::create_dir_all(&nested).unwrap();
    for suffix in [
        "mp4", "MKV", "avi", "MoV", "webm", "wmv", "flv", "m4v", "ts", "m2ts", "MtS", "m2t", "3GP",
        "3g2", "asf", "QT", "f4v", "txt", "m3u", "pls", "xspf", "exe", "mp4.exe",
    ] {
        let bytes: &[u8] = if matches!(suffix, "ts" | "m2ts" | "MtS" | "m2t") {
            &[0x47; 564]
        } else {
            b"file"
        };
        fs::write(nested.join(format!("Иван.{suffix}")), bytes).unwrap();
    }
    fs::write(nested.join("code.mts"), b"export const value = true;").unwrap();
    fs::hard_link(nested.join("Иван.mp4"), root.join("copy.MP4")).unwrap();
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    assert_eq!(ALLOWED_EXTENSIONS.len(), 17);
    assert_eq!(scan_directory(&root, &db).unwrap().matched, 18);
    assert_eq!(db.queue_counts().unwrap().pending, 18);
    assert_eq!(
        db.query_feed(&FeedQuery {
            rel_dir: Some("Фильмы".into()),
            ..Default::default()
        })
        .unwrap()
        .len(),
        17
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
fn feed_pagination_and_folders_groups_paths_before_counting_children() {
    let temp = Temp::new();
    let path = temp.path().join("folders.sqlite");
    let db = Db::open(&path).unwrap();
    for folder in [
        "Сезон 2",
        "Сезон 2/Клипы",
        "Сезон 2/Клипы/Бонус",
        "Сезон 10",
    ] {
        for file in ["Кадр_%.mp4", "КадрXX.mp4", "Другое.mp4"] {
            db.upsert_scanned_file(&format!("Дом/{folder}/{file}"), 1, 1)
                .unwrap();
        }
    }
    db.upsert_scanned_file("Дом/Прямой.mp4", 1, 1).unwrap();
    db.upsert_scanned_file("Дом0/Мимо/Кадр_%.mp4", 1, 1)
        .unwrap();
    let hidden = db
        .upsert_scanned_file("Дом/Скрыто/Кадр_%.mp4", 1, 1)
        .unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute("UPDATE videos SET listed=0 WHERE id=?1", params![hidden])
        .unwrap();
    conn.execute(
        "INSERT INTO created_folders(rel_dir) VALUES('Дом/Сезон 2/Пусто'),('Дом/Сезон 3')",
        params![],
    )
    .unwrap();
    let reader = Db::open_catalog(&path).unwrap();
    let children = |parent, search| {
        reader
            .child_folders(parent, search)
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.count))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        children("Дом", ""),
        vec![
            ("Сезон 2".to_owned(), 9),
            ("Сезон 3".to_owned(), 0),
            ("Сезон 10".to_owned(), 3)
        ]
    );
    assert_eq!(
        children("Дом", "кадр_%"),
        vec![("Сезон 2".to_owned(), 3), ("Сезон 10".to_owned(), 1)]
    );
    assert_eq!(
        children("Дом/Сезон 2", ""),
        vec![("Клипы".to_owned(), 6), ("Пусто".to_owned(), 0)]
    );
    assert!(children("Дом", "Нет совпадений").is_empty());
    assert_eq!(
        children("", "кадр_%"),
        vec![("Дом".to_owned(), 4), ("Дом0".to_owned(), 1)]
    );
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
            "UPDATE videos SET added_at=?1, duration_ms=?3 WHERE id=?2",
            params![index / 3, id, 1000 + (index * 37) % 17],
        )
        .unwrap();
    }
    assert_eq!(db.count_feed(&FeedQuery::default()).unwrap(), 2500);
    for sort in [Sort::Added, Sort::Title, Sort::Shortest, Sort::Longest] {
        let mut ids = BTreeSet::new();
        let mut previous = None;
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
                let key = match sort {
                    Sort::Added => (-c.added_at, -c.id),
                    Sort::Title => {
                        assert_eq!(c.title, format!("Видео {:04}", page as usize * 100 + i));
                        continue;
                    }
                    Sort::Shortest => (c.duration_ms.unwrap(), c.id),
                    Sort::Longest => (-c.duration_ms.unwrap(), -c.id),
                };
                if let Some(previous) = previous {
                    assert!(key > previous);
                }
                previous = Some(key);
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
    q.sort = local_video_library::db::Sort::Title;
    assert_eq!(db.query_feed(&q).unwrap()[0].title, "Ещё");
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

#[test]
fn transport_stream_boundaries_and_rescan_preserve_status() {
    use local_video_library::{db::QueueCounts, scanner::scan_directory};
    use std::fs;
    let dir = Temp::new();
    let root = dir.path().join("Мои видео.MKV");
    fs::create_dir(&root).unwrap();
    for stride in [188, 192, 204] {
        for offset in [0, 4, 4095 - 2 * stride] {
            let mut bytes = vec![0; offset + 2 * stride + 1];
            for index in 0..3 {
                bytes[offset + index * stride] = 0x47;
            }
            fs::write(root.join(format!("sync-{stride}-{offset}.Ts")), &bytes).unwrap();
            bytes.pop();
            fs::write(root.join(format!("short-{stride}-{offset}.ts")), bytes).unwrap();
        }
    }
    fs::write(root.join("all-too-short.TS"), [0x47; 376]).unwrap();
    fs::write(root.join("last-byte.ts"), [0x47; 377]).unwrap();
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    for _ in 0..2 {
        let state = scan_directory(&root, &db).unwrap();
        assert_eq!((state.matched, state.skipped), (10, 10));
        assert!(
            db.query_feed(&FeedQuery::default())
                .unwrap()
                .iter()
                .all(|v| v.rel_path.starts_with("sync-") || v.rel_path == "last-byte.ts")
        );
        while let Some(job) = db.next_pending_job().unwrap() {
            db.finish_job(&job, 5000, "1.jpg").unwrap();
        }
    }
    db.save_position(1, 1111).unwrap();
    fs::write(root.join("last-byte.ts"), [0x47; 378]).unwrap();
    fs::write(root.join("all-too-short.TS"), [0x47; 377]).unwrap();
    let state = scan_directory(&root, &db).unwrap();
    assert_eq!((state.matched, state.skipped), (11, 9));
    assert_eq!(
        db.queue_counts().unwrap(),
        QueueCounts {
            done: 9,
            pending: 2,
            failed: 0
        }
    );
    assert_eq!(db.position(1).unwrap(), Some(1111));
}

#[test]
fn series_sort_numbers_cyrillic_and_added_dates_across_restarts() {
    use local_video_library::db::Sort;
    let temp = Temp::new();
    let file = temp.path().join("series.sqlite");
    let db = Db::open(&file).unwrap();
    let titles = [
        "Лекция 10",
        "лекция 2",
        "ЛЕКЦИЯ 1",
        "Журнал",
        "Ёлка",
        "Лекция 11",
        "Лекция 1234567890123456789012345",
    ];
    let mut ids = Vec::new();
    for title in titles {
        let id = db
            .upsert_scanned_file(&format!("Курс/{title}.mkv"), 14, 7)
            .unwrap();
        db.save_position(id, 15).unwrap();
        ids.push(id);
    }
    let raw = Connection::open(&file).unwrap();
    raw.execute(
        "UPDATE videos SET added_at=CASE WHEN id=?1 THEN 23 ELSE 22 END",
        params![ids[0]],
    )
    .unwrap();
    drop(raw);
    drop(db);
    let db = Db::open(&file).unwrap();
    db.upsert_scanned_file("Курс/Лекция 11.mkv", 15, 23)
        .unwrap();
    for continuing in [false, true] {
        let query = FeedQuery {
            sort: Sort::Title,
            rel_dir: Some("Курс".into()),
            continuing,
            ..Default::default()
        };
        let rows = db.query_feed(&query).unwrap();
        let ordered = rows.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ordered, [4, 3, 2, 1, 0, 5, 6].map(|i| ids[i]));
        for pair in ordered.windows(2) {
            assert_eq!(db.next_video_in_folder(pair[0]).unwrap(), Some(pair[1]));
            assert_eq!(db.previous_video_in_folder(pair[1]).unwrap(), Some(pair[0]));
        }
        assert_eq!(
            db.next_video_in_folder(*ordered.last().unwrap()).unwrap(),
            None
        );
    }
    let date = db.query_feed(&FeedQuery::default()).unwrap();
    assert_eq!(date[0].id, ids[0]);
    assert_eq!(date[1].id, ids[6]);
    assert_eq!(date[2].added_at, 22);
}

#[test]
fn older_catalog_gains_natural_order_without_losing_previews_or_history() {
    use local_video_library::db::Sort;
    let temp = Temp::new();
    let file = temp.path().join("older.sqlite");
    let db = Db::open(&file).unwrap();
    let first = db
        .upsert_scanned_file("Сезон 10/Часть 10.mkv", 300, 1)
        .unwrap();
    db.upsert_scanned_file("Сезон 2/Часть 02.mkv", 300, 1)
        .unwrap();
    db.save_position(first, 40).unwrap();
    let old = db.next_pending_job().unwrap().unwrap();
    db.finish_job(&old, 1000, "1.jpg").unwrap();
    drop(db);
    let c = Connection::open(&file).unwrap();
    for sql in [
        "DROP INDEX idx_natural_title",
        "DROP INDEX idx_natural_dir",
        "DROP INDEX idx_missing_key",
        "ALTER TABLE videos DROP COLUMN title_key",
    ] {
        c.execute(sql, params![]).unwrap();
    }
    drop(c);
    let db = Db::open(&file).unwrap();
    let rows = db
        .query_feed(&FeedQuery {
            sort: Sort::Title,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows[0].title, "Часть 02");
    assert_eq!(rows[1].id, first);
    assert_eq!(rows[1].position_ms, Some(40));
    assert_eq!(rows[1].thumb_path.as_deref(), Some("1.jpg"));
    assert_eq!(db.child_folders("", "").unwrap()[0].name, "Сезон 2");
    assert_eq!(
        db.count_feed(&FeedQuery {
            search: "02".into(),
            ..Default::default()
        })
        .unwrap(),
        1
    );
}

#[test]
fn timed_notes_keep_their_video_time_and_text_across_scans() {
    let dir = Temp::new();
    let path = dir.path().join("notes.sqlite");
    let db = Db::open(&path).unwrap();
    let a = db.upsert_scanned_file("a.mp4", 12, 1).unwrap();
    let b = db.upsert_scanned_file("b.mp4", 12, 1).unwrap();
    let title = "Это 100% 'пример'_\nВторая строка";
    let last = db.add_note(a, 91_321, title).unwrap();
    let first = db.add_note(a, 0, " Сначала ").unwrap();
    let same_time = db.add_note(a, 0, "Дальше").unwrap();
    assert!(db.add_note(a, -1, "Ошибка").is_err());
    assert!(db.add_note(a, 1, "   ").is_err());
    assert!(db.edit_note(a, first, &"я".repeat(4097)).is_err());
    assert!(db.edit_note(b, last, "Не тот ролик").is_err());
    assert!(db.delete_note(b, last).is_err());
    assert!(db.notes(b).unwrap().is_empty());
    assert_eq!(db.notes(a).unwrap()[0].body, "Сначала");
    db.edit_note(a, first, "Новый текст").unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    let videos = dir.path().join("Видео");
    std::fs::create_dir(&videos).unwrap();
    std::fs::write(videos.join("a.mp4"), [0; 12]).unwrap();
    assert_eq!(scan_directory(&videos, &db).unwrap().matched, 1);
    let notes = db.notes(a).unwrap();
    assert_eq!(
        notes.iter().map(|n| n.id).collect::<Vec<_>>(),
        [first, same_time, last]
    );
    assert_eq!(notes[0].body, "Новый текст");
    assert_eq!(notes[2].body, title);
    assert_eq!(notes[2].position_ms, 91_321);
    db.delete_note(a, first).unwrap();
    assert_eq!(db.notes(a).unwrap().len(), 2);
    assert!(db.delete_note(a, first).is_err());
}

#[test]
fn catalog_reader_history_keeps_tie_order_and_never_writes() {
    let dir = Temp::new();
    let file = dir.path().join("reader.sqlite");
    assert!(Db::open_catalog(&file).is_err());
    assert!(!file.exists());
    let writer = Db::open(&file).unwrap();
    let reader = Db::open_catalog(&file).unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        let id = writer
            .upsert_scanned_file(&format!("Folder/{i}.mp4"), 1, 1)
            .unwrap();
        ids.push(id);
        writer.save_position(id, 5000).unwrap();
    }
    let sql = Connection::open(&file).unwrap();
    sql.execute("UPDATE playback_progress SET updated_at=100", [])
        .unwrap();
    let q = FeedQuery {
        continuing: true,
        ..Default::default()
    };
    let got = reader
        .query_feed(&q)
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    ids.reverse();
    assert_eq!(got, ids);
    assert!(reader.save_position(ids[0], 6000).is_err());
    let (count, children) = reader
        .catalog_summary(&FeedQuery {
            rel_dir: Some(String::new()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].count, 3);
}
