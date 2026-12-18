//! An explicit click hands one local file to the native picker. Frame does
//! not choose a service, send data, or place anything on the clipboard.
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod native;
#[cfg(windows)]
#[path = "windows.rs"]
mod native;

use crate::AppWindow;
use local_video_library::locale::tr;
use local_video_library::{
    db::SavedLibraryRoot,
    player,
    volume::{self, VolumeStatus},
};
use slint::{ComponentHandle, winit_030::WinitWindowAccessor};
use std::{io, path::PathBuf};

pub fn bind(w: &AppWindow, root: SavedLibraryRoot, relative: String) {
    let ui = w.as_weak();
    w.on_share(move || {
        if let Some(w) = ui.upgrade()
            && w.get_video_fullscreen()
            && w.get_has_frame()
            && !w.get_share_busy()
        {
            request(&w, &root, &relative, None);
        }
    });
}

// Keep the menu tied to the original relative path even if a history
// checkpoint reorders the catalog while the menu is open.
pub fn bind_catalog(w: &AppWindow, root: Option<SavedLibraryRoot>, generation: u64) {
    w.invoke_dismiss_card_menu();
    w.set_catalog_token(generation.to_string().into());
    w.set_share_busy(false);
    let ui = w.as_weak();
    w.on_share_card(move |relative, x, y| {
        if let (Some(w), Some(root)) = (ui.upgrade(), root.as_ref())
            && !w.get_loading()
            && !w.get_share_busy()
            && (!w.get_in_player() || w.get_pip())
        {
            request(&w, root, &relative, Some((x, y)));
        }
    });
}

fn source(root: &SavedLibraryRoot, relative: &str) -> io::Result<PathBuf> {
    let VolumeStatus::Available(path) = volume::resolve_root_path(root) else {
        return Err(io::Error::other("Диск отключён"));
    };
    player::resolve_video(&path, relative)
}

fn present(w: &AppWindow, file: Option<native::File>, card: Option<(f32, f32)>) {
    let Some(file) = file else {
        w.invoke_notice(
            tr(
                "Файл недоступен. Проверьте подключение диска.",
                "File unavailable. Check the drive connection.",
            )
            .into(),
        );
        return;
    };
    let shown = w
        .window()
        .with_winit_window(|native| native::show(native, file, card));
    if shown != Some(true) {
        w.invoke_notice(
            tr(
                "Не удалось открыть системное меню «Поделиться»",
                "Couldn’t open the system share menu",
            )
            .into(),
        );
    }
}

fn request(w: &AppWindow, root: &SavedLibraryRoot, relative: &str, card: Option<(f32, f32)>) {
    // AppKit requires showRelativeToRect:ofView:preferredEdge: during
    // mouseDown. Check the original volume and path on that same event.
    #[cfg(target_os = "macos")]
    present(
        w,
        source(root, relative).ok().and_then(native::prepare),
        card,
    );

    // The StorageFile API is asynchronous. Do not block the window STA
    // waiting for an operation which may itself need the message pump.
    #[cfg(windows)]
    {
        let window = w.as_weak();
        let token = w.get_media_token().to_string();
        let catalog = w.get_catalog_token().to_string();
        let (root, relative) = (root.clone(), relative.to_owned());
        w.set_share_busy(true);
        let result = std::thread::Builder::new()
            .name("frame-share".into())
            .spawn(move || {
                let file = source(&root, &relative).ok().and_then(native::prepare);
                let _ = window.upgrade_in_event_loop(move |w| {
                    if w.get_catalog_token() != catalog || w.get_media_token() != token {
                        return;
                    }
                    w.set_share_busy(false);
                    let visible = if card.is_some() {
                        !w.get_loading() && (!w.get_in_player() || w.get_pip())
                    } else {
                        w.get_video_fullscreen() && w.get_has_frame()
                    };
                    if visible {
                        present(&w, file, card);
                    }
                });
            });
        if result.is_err() {
            w.set_share_busy(false);
            w.invoke_notice(tr("Не удалось подготовить файл", "Couldn’t prepare file").into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn share_revalidates_the_video_and_rejects_missing_or_external_paths() {
        let tmp = crate::common::Temp::new();
        let dir = tmp.path().join("Видео");
        fs::create_dir(&dir).unwrap();
        let root = volume::save_root(&dir).unwrap();
        let file = dir.join("Кадр 1 # &.mp4");
        fs::write(&file, b"local").unwrap();
        assert_eq!(
            source(&root, "Кадр 1 # &.mp4").unwrap(),
            file.canonicalize().unwrap()
        );
        assert_eq!(fs::read(&file).unwrap(), b"local");
        fs::write(tmp.path().join("outside.mp4"), b"outside").unwrap();
        for path in [
            "../outside.mp4",
            "https://example.org/a.mp4",
            "gone.mp4",
            "items.m3u",
            "/tmp/file.mp4",
        ] {
            assert!(source(&root, path).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path().join("outside.mp4"), dir.join("link.mp4"))
                .unwrap();
            assert!(source(&root, "link.mp4").is_err());
        }
    }
}
