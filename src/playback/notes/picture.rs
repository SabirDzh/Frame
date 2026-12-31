use crate::{AppWindow, NoteTools};
use local_video_library::{locale::tr, volume};
use slint::{
    ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, winit_030::WinitWindowAccessor,
};
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
};

pub(super) struct Picture {
    pub data: Vec<u8>,
    pub thumbnail: Vec<u8>,
}

type Pending = Arc<Mutex<Option<Arc<Picture>>>>;
const LIMIT: u64 = 16 * 1024 * 1024;

// Inspect dimensions before asking the image decoder to allocate a framebuffer.
fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") && data.get(12..16)? == b"IHDR" {
        return Some((
            u32::from_be_bytes(data.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(data.get(20..24)?.try_into().ok()?),
        ));
    }
    let mut bytes = data.strip_prefix(&[0xff, 0xd8])?;
    while bytes.starts_with(&[0xff]) {
        bytes = bytes.strip_prefix(&[0xff])?;
        if bytes.first() == Some(&0xff) {
            continue;
        }
        let marker = *bytes.first()?;
        let size = u16::from_be_bytes(bytes.get(1..3)?.try_into().ok()?) as usize;
        if size < 2 || matches!(marker, 0xda | 0xd9) {
            return None;
        }
        if matches!(marker, 0xc0..=0xc2) && size >= 8 {
            let word = |n| Some(u16::from_be_bytes(bytes.get(n..n + 2)?.try_into().ok()?) as u32);
            return Some((word(6)?, word(4)?));
        }
        bytes = bytes.get(1 + size..)?;
    }
    None
}

pub(super) fn decode(data: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let (w, h) = dimensions(data)?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 24_000_000 || data.len() as u64 > LIMIT {
        return None;
    }
    let kind = if data.starts_with(b"\x89PNG") {
        "png"
    } else {
        "jpg"
    };
    Image::load_from_data(data, Some(kind)).ok()?.to_rgba8()
}

fn read(path: &Path) -> Option<Picture> {
    let parent = volume::local_directory(path.parent()?).ok()?;
    let path = parent.join(path.file_name()?);
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT || path.canonicalize().ok()? != path {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut data)
        .ok()?;
    let pixels = decode(&data)?;
    let (w, h) = (pixels.width(), pixels.height());
    let scale = (200. / w as f64).min(120. / h as f64).min(1.);
    let (tw, th) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    // Width, height, then tightly packed RGBA8. The list never decodes originals.
    let mut thumbnail = vec![tw as u8, th as u8];
    let bytes = pixels.as_bytes();
    for y in 0..th {
        for x in 0..tw {
            let offset = ((y * h / th) * w + x * w / tw) as usize * 4;
            thumbnail.extend_from_slice(&bytes[offset..offset + 4]);
        }
    }
    Some(Picture { data, thumbnail })
}

pub(super) fn preview(bytes: &[u8]) -> Option<Image> {
    let (&w, bytes) = bytes.split_first()?;
    let (&h, bytes) = bytes.split_first()?;
    if w == 0 || h == 0 || bytes.len() != w as usize * h as usize * 4 {
        return None;
    }
    Some(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(
        bytes,
        w.into(),
        h.into(),
    )))
}

pub(super) fn bind(w: &AppWindow) -> Pending {
    let pending = Pending::default();
    let reset = pending.clone();
    let weak = w.as_weak();
    w.global::<NoteTools>().on_discard(move || {
        if let Some(window) = weak.upgrade() {
            window.set_notes_error(Default::default());
        }
        reset.lock().unwrap().take();
    });
    let ui = w.as_weak();
    let slot = pending.clone();
    w.global::<NoteTools>().on_pick(move || {
        let Some(w) = ui.upgrade() else { return };
        if !w.get_taking_notes() || w.get_notes_busy() {
            return;
        }
        let token = w.get_media_token().to_string();
        let Some(path) = w
            .window()
            .with_winit_window(crate::picker::native::picture)
            .flatten()
        else {
            return;
        };
        let generation = w.global::<NoteTools>().get_generation();
        w.set_notes_busy(true);
        w.set_notes_error(Default::default());
        let ui = w.as_weak();
        let slot = slot.clone();
        let task = std::thread::Builder::new()
            .name("note-image".into())
            .spawn(move || {
                let picture = read(&path);
                let _ = ui.upgrade_in_event_loop(move |w| {
                    let tools = w.global::<NoteTools>();
                    if !w.get_taking_notes()
                        || w.get_media_token() != token
                        || tools.get_generation() != generation
                    {
                        return;
                    }
                    w.set_notes_busy(false);
                    if let Some(photo) = picture
                        && let Some(image) = preview(&photo.thumbnail)
                    {
                        *slot.lock().unwrap() = Some(Arc::new(photo));
                        tools.set_picture(image);
                    } else {
                        w.set_notes_error(
                            tr(
                                "Выберите PNG или JPEG до 16 МБ и 24 Мп",
                                "Choose a PNG or JPEG up to 16 MB and 24 MP",
                            )
                            .into(),
                        );
                    }
                });
            });
        if task.is_err() {
            w.set_notes_busy(false);
            w.set_notes_error(tr("Не удалось открыть изображение", "Couldn't open image").into());
        }
    });
    pending
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Temp;
    use local_video_library::db::{Db, NoteImage};

    #[test]
    fn timed_notes_reopen_attachment_after_original_moves_and_roll_back_invalid_edits() {
        let temp = Temp::new();
        let db_path = temp.path().join("notes.sqlite");
        let db = Db::open(&db_path).unwrap();
        let id = db.upsert_scanned_file("note.mp4", 9, 0).unwrap();
        let other = db.upsert_scanned_file("other.mp4", 10, 0).unwrap();
        let source = temp.path().join("кадр.png");
        // Use the first PNG in the project's Windows icon as a small local fixture.
        let ico = include_bytes!("../../../assets/Frame.ico");
        let offset = u32::from_le_bytes(ico[18..22].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(ico[14..18].try_into().unwrap()) as usize;
        std::fs::write(&source, &ico[offset..offset + size]).unwrap();
        let photo = read(&source).unwrap();
        assert_eq!(preview(&photo.thumbnail).unwrap().size().width, 16);
        let key = db
            .save_note(
                id,
                None,
                3500,
                "",
                NoteImage::Replace {
                    data: &photo.data,
                    thumbnail: &photo.thumbnail,
                },
            )
            .unwrap();
        drop(db);
        std::fs::rename(&source, temp.path().join("moved.png")).unwrap();
        let db = Db::open(&db_path).unwrap();
        let note = db.notes(id).unwrap().pop().unwrap();
        assert!(note.body.is_empty());
        assert_eq!(note.thumbnail.unwrap(), photo.thumbnail);
        assert!(db.note_image(other, key).is_err());
        assert!(
            db.save_note(other, Some(key), 1000, "text", NoteImage::Remove)
                .is_err()
        );
        db.save_note(id, Some(key), 2400, "**Текст** в 0:02", NoteImage::Keep)
            .unwrap();
        assert!(
            db.save_note(
                id,
                Some(key),
                12,
                "bad",
                NoteImage::Replace {
                    data: &[],
                    thumbnail: &photo.thumbnail
                }
            )
            .is_err()
        );
        assert_eq!(db.note_time(id, key).unwrap(), 2400);
        assert_eq!(db.note_image(id, key).unwrap(), photo.data);
        db.save_note(id, Some(key), 2200, "Без фото", NoteImage::Remove)
            .unwrap();
        assert!(db.note_image(id, key).is_err());
        db.save_note(
            id,
            Some(key),
            3000,
            "Изображение",
            NoteImage::Replace {
                data: &photo.data,
                thumbnail: &photo.thumbnail,
            },
        )
        .unwrap();
        db.delete_note(id, key).unwrap();
        let sql = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(
            sql.query_row("SELECT COUNT(*) FROM note_images", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(decode(b"not an image").is_none());
        assert!(preview(&[1, 2, 3]).is_none());
    }
}
