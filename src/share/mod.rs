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
    player::{self, FileIdentity},
    volume::{self, VolumeStatus},
};
use slint::{ComponentHandle, winit_030::WinitWindowAccessor};
use std::{cell::RefCell, io, path::PathBuf, rc::Rc};

/// Capture the file when the user selects it, before showing the card menu
/// or opening the media for playback. A new lookup alone is not consent
/// to share a replacement file at the same relative path.
#[derive(Clone)]
pub(crate) struct Selection {
    root: SavedLibraryRoot,
    relative: String,
    path: PathBuf,
    identity: FileIdentity,
}
impl Selection {
    pub(crate) fn new(
        root: SavedLibraryRoot,
        relative: String,
        path: PathBuf,
        size: i64,
        mtime: i64,
    ) -> Option<Self> {
        let identity = FileIdentity::read(&path).ok()?;
        identity.matches_catalog(size, mtime).then_some(Self {
            root,
            relative,
            path,
            identity,
        })
    }

    pub(crate) fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    fn from_card(root: &SavedLibraryRoot, relative: &str, token: &str) -> Option<Self> {
        let mut parts = token.split(':');
        let _id = parts.next()?.parse::<i64>().ok()?;
        let size = parts.next()?.parse().ok()?;
        let mtime = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let path = source(root, relative).ok()?;
        Self::new(root.clone(), relative.into(), path, size, mtime)
    }

    fn check(&self) -> io::Result<PathBuf> {
        let path = source(&self.root, &self.relative)?;
        if path != self.path || !self.identity.matches(&path)? {
            return Err(io::Error::other("Selected video changed"));
        }
        Ok(path)
    }
}

pub(crate) fn bind(w: &AppWindow, selection: Option<Selection>) {
    let ui = w.as_weak();
    w.on_share(move || {
        if let Some(w) = ui.upgrade()
            && w.get_video_fullscreen()
            && w.get_has_frame()
            && !w.get_share_busy()
        {
            if let Some(selection) = &selection {
                request(&w, selection, None);
            } else {
                changed(&w);
            }
        }
    });
}

// Keep the menu tied to the original relative path AND the file identity
// even if history reorders the catalog or another app replaces the file.
pub fn bind_catalog(w: &AppWindow, root: Option<SavedLibraryRoot>, generation: u64) {
    w.invoke_dismiss_card_menu();
    w.set_catalog_token(generation.to_string().into());
    w.set_share_busy(false);
    let selected = Rc::new(RefCell::new(None::<Selection>));
    let on_selected = selected.clone();
    let ui = w.as_weak();
    w.on_share_card_selected(move |relative, token| {
        let selection = ui
            .upgrade()
            .filter(|w| !w.get_loading() && !w.get_watching())
            .and_then(|_| Selection::from_card(root.as_ref()?, &relative, &token));
        *on_selected.borrow_mut() = selection;
    });
    let on_cleared = selected.clone();
    w.on_share_card_cleared(move || {
        on_cleared.borrow_mut().take();
    });
    let ui = w.as_weak();
    w.on_share_card(move |relative, x, y| {
        if let Some(w) = ui.upgrade()
            && !w.get_loading()
            && !w.get_share_busy()
            && !w.get_watching()
        {
            let selection = selected.borrow_mut().take();
            if let Some(selection) = selection.filter(|s| s.relative == relative.as_str()) {
                request(&w, &selection, Some((x, y)));
            } else {
                changed(&w);
            }
        }
    });
}

fn source(root: &SavedLibraryRoot, relative: &str) -> io::Result<PathBuf> {
    let VolumeStatus::Available(path) = volume::resolve_root_path(root) else {
        return Err(io::Error::other("Диск отключён"));
    };
    player::resolve_video(&path, relative)
}

fn changed(w: &AppWindow) {
    w.invoke_notice(
        tr(
            "Файл изменился или недоступен. Выберите видео заново.",
            "The file changed or is unavailable. Select the video again.",
        )
        .into(),
    );
}

fn present(
    w: &AppWindow,
    selection: Selection,
    file: Option<native::File>,
    card: Option<(f32, f32)>,
) {
    let Some(file) = file.filter(|_| selection.check().is_ok()) else {
        changed(w);
        return;
    };
    let shown = w
        .window()
        .with_winit_window(|native| native::show(native, file, selection, card));
    if shown != Some(true) {
        changed(w);
    }
}

fn request(w: &AppWindow, selection: &Selection, card: Option<(f32, f32)>) {
    // AppKit requires showRelativeToRect:ofView:preferredEdge: during
    // mouseDown. Check the original volume and identity on that same event.
    #[cfg(target_os = "macos")]
    present(
        w,
        selection.clone(),
        selection.check().ok().and_then(native::prepare),
        card,
    );

    // The StorageFile API is asynchronous. Do not block the window STA
    // waiting for an operation which may itself need the message pump.
    #[cfg(windows)]
    {
        let window = w.as_weak();
        let token = w.get_media_token().to_string();
        let catalog = w.get_catalog_token().to_string();
        let selection = selection.clone();
        w.set_share_busy(true);
        let result = std::thread::Builder::new()
            .name("frame-share".into())
            .spawn(move || {
                let file = selection.check().ok().and_then(native::prepare);
                let _ = window.upgrade_in_event_loop(move |w| {
                    if w.get_catalog_token() != catalog || w.get_media_token() != token {
                        return;
                    }
                    w.set_share_busy(false);
                    let visible = if card.is_some() {
                        !w.get_loading() && !w.get_watching()
                    } else {
                        w.get_video_fullscreen() && w.get_has_frame()
                    };
                    if visible {
                        present(&w, selection, file, card);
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
    fn share_revalidates_selected_identity_even_with_same_size_and_mtime() {
        let tmp = crate::common::Temp::new();
        let root = volume::save_root(tmp.path()).unwrap();
        let relative = "clip.mp4";
        let path = tmp.path().join(relative);
        fs::write(&path, b"old").unwrap();
        let file = source(&root, relative).unwrap();
        let stamp = file.metadata().unwrap().modified().unwrap();
        let ns = stamp
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let token = format!("42:3:{ns}");
        let chosen = Selection::from_card(&root, relative, &token).unwrap();
        assert_eq!(chosen.check().unwrap(), file);
        assert!(Selection::from_card(&root, relative, "42:4:0").is_none());

        // Preserve the original handle and the indexed size/timestamp. The
        // new inode/file-ID must never be treated as the user's old selection.
        fs::rename(&file, tmp.path().join("old.mp4")).unwrap();
        fs::write(&path, b"new").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        let replacement = FileIdentity::read(&file).unwrap();
        assert!(replacement.matches_catalog(3, ns as i64));
        assert!(chosen.check().is_err());
        assert_ne!(chosen.identity, replacement);
        let fresh = Selection::from_card(&root, relative, &token).unwrap();
        assert_eq!(fresh.check().unwrap(), file);
    }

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
