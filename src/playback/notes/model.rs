//! Keep the exact database ordering even when two timestamps look identical.
use super::{TimedNote, clock, picture, text};
use local_video_library::db::VideoNote;
use slint::{Model, ModelNotify, ModelTracker};
use std::cell::RefCell;

struct Entry {
    note: VideoNote,
    rendered: Option<TimedNote>,
}

impl Entry {
    fn new(note: VideoNote) -> Self {
        Self {
            note,
            rendered: None,
        }
    }

    fn key(&self) -> (i64, i64) {
        (self.note.position_ms, self.note.id)
    }

    // Let ListView decide which rows need Markdown and an image. Once a row
    // has been materialized the original text and RGBA bytes can be released.
    fn data(&mut self, duration: i64) -> &mut TimedNote {
        let note = &mut self.note;
        self.rendered.get_or_insert_with(|| {
            let body = std::mem::take(&mut note.body);
            let (rendered, links) = text::render(&body, duration);
            TimedNote {
                key: note.id.to_string().into(),
                time: clock(note.position_ms).into(),
                body: body.into(),
                rendered,
                links,
                picture: note
                    .thumbnail
                    .take()
                    .as_deref()
                    .and_then(picture::preview)
                    .unwrap_or_default(),
            }
        })
    }
}

pub(super) struct Notes {
    rows: RefCell<Vec<Entry>>,
    notify: ModelNotify,
    duration: i64,
}

impl Notes {
    pub(super) fn new(notes: Vec<VideoNote>, duration: i64) -> Self {
        Self {
            rows: RefCell::new(notes.into_iter().map(Entry::new).collect()),
            notify: ModelNotify::default(),
            duration,
        }
    }

    pub(super) fn save(&self, note: VideoNote, keep_picture: bool) {
        let mut rows = self.rows.borrow_mut();
        let mut entry = Entry::new(note);
        let mut index = rows.partition_point(|r| r.key() < entry.key());
        if let Some(old) = rows.iter().position(|r| r.note.id == entry.note.id) {
            if keep_picture {
                if let Some(previous) = rows[old].rendered.take() {
                    entry.data(self.duration).picture = previous.picture;
                } else {
                    entry.note.thumbnail = rows[old].note.thumbnail.take();
                }
            }
            // partition_point counted the previous row when moving forward.
            if old < index {
                index -= 1;
            }
            if old == index {
                rows[old] = entry;
                drop(rows);
                self.notify.row_changed(index);
                return;
            }
            rows.remove(old);
            drop(rows);
            self.notify.row_removed(old, 1);
            rows = self.rows.borrow_mut();
        }
        rows.insert(index, entry);
        drop(rows);
        self.notify.row_added(index, 1);
    }

    pub(super) fn remove(&self, id: i64) {
        let mut rows = self.rows.borrow_mut();
        if let Some(index) = rows.iter().position(|r| r.note.id == id) {
            rows.remove(index);
            drop(rows);
            self.notify.row_removed(index, 1);
        }
    }
}

impl Model for Notes {
    type Data = TimedNote;

    fn row_count(&self) -> usize {
        self.rows.borrow().len()
    }

    fn row_data(&self, index: usize) -> Option<TimedNote> {
        Some(
            self.rows
                .borrow_mut()
                .get_mut(index)?
                .data(self.duration)
                .clone(),
        )
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: i64, position_ms: i64) -> VideoNote {
        VideoNote {
            id,
            position_ms,
            body: format!("**{id}** 0:23"),
            thumbnail: None,
        }
    }

    #[test]
    fn timed_notes_reorder_by_exact_time_then_id_and_remove_only_the_target() {
        let notes = Notes::new(vec![note(3, 1100), note(2, 1500), note(5, 1500)], 60_000);
        let ids = || {
            notes
                .rows
                .borrow()
                .iter()
                .map(|r| r.note.id)
                .collect::<Vec<_>>()
        };
        notes.save(note(4, 1500), false);
        assert_eq!(ids(), [3, 2, 4, 5]);
        notes.save(note(3, 1500), false);
        assert_eq!(ids(), [2, 3, 4, 5]);
        notes.save(note(5, 1000), false);
        assert_eq!(ids(), [5, 2, 3, 4]);
        notes.save(note(3, 1600), false);
        assert_eq!(ids(), [5, 2, 4, 3]);
        notes.remove(2);
        notes.remove(42);
        assert_eq!(ids(), [5, 4, 3]);
        assert!(notes.row_data(3).is_none());
    }

    #[test]
    fn timed_notes_edit_keeps_existing_images_and_skips_unseen_rows() {
        let photo = |id| VideoNote {
            thumbnail: Some(vec![1, 1, 30, 40, 50, 255]),
            ..note(id, id * 1000)
        };
        let notes = Notes::new(vec![photo(1), photo(2), photo(3)], 60_000);
        let picture = notes.row_data(0).unwrap().picture;
        assert_eq!(picture.size().width, 1);
        let unseen = notes.rows.borrow()[2]
            .note
            .thumbnail
            .as_ref()
            .unwrap()
            .as_ptr();
        notes.save(
            VideoNote {
                body: "Исправлено".into(),
                ..note(1, 2500)
            },
            true,
        );
        let edited = notes.row_data(1).unwrap();
        assert_eq!(edited.body, "Исправлено");
        assert_eq!(edited.picture, picture);
        assert!(!edited.links);
        assert!(notes.rows.borrow()[2].rendered.is_none());
        assert_eq!(
            notes.rows.borrow()[2]
                .note
                .thumbnail
                .as_ref()
                .unwrap()
                .as_ptr(),
            unseen
        );
        notes.save(note(2, 2000), true);
        assert_eq!(notes.row_data(0).unwrap().picture.size().width, 1);
        notes.save(note(1, 2500), false);
        assert_eq!(notes.row_data(1).unwrap().picture.size().width, 0);
        notes.save(photo(1), false);
        let restored = notes.row_data(0).unwrap();
        assert_eq!(restored.picture.size().width, 1);
        assert!(restored.links);
    }
}
