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
