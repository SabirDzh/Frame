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
