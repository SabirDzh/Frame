mod model;
mod picture;
mod text;
use super::{Advance, AppWindow, Db, Playback, PlayerAction, Request, State, Weak, clock, send};
use crate::{NoteAction, NoteTools, TimedNote};
use local_video_library::db::{DbError, NoteImage, VideoNote};
use local_video_library::locale::tr;
use model::Notes;
use slint::{ComponentHandle, Image, Model, ModelRc};
use std::{
    sync::{Arc, mpsc::Sender},
    time::Instant,
};

pub struct Event {
    serial: u64,
    op: NoteAction,
    key: String,
    body: String,
    time: String,
    has_picture: bool,
    picture: Option<Arc<picture::Picture>>,
}

pub fn bind(w: &AppWindow, tx: Sender<Request>) {
    let pending = picture::bind(w);
    w.global::<NoteTools>()
        .on_format(|body, anchor, cursor, mark| text::format(&body, anchor, cursor, &mark));
    let ui = w.as_weak();
    w.on_note(move |op, key, draft| {
        let Some(w) = ui.upgrade() else { return };
        if op == NoteAction::Close {
            // The player can stay open long after the panel disappears.
            w.set_video_notes(Default::default());
        }
        let Ok(serial) = w.get_media_token().parse() else {
            return;
        };
        w.set_notes_busy(op != NoteAction::Close);
        w.set_notes_error(Default::default());
        let _ = tx.send(Request::Note(Event {
            serial,
            op,
            key: key.to_string(),
            body: draft.body.to_string(),
            time: draft.time.to_string(),
            has_picture: draft.has_picture,
            picture: if draft.has_picture {
                pending.lock().unwrap().clone()
            } else {
                None
            },
        }));
    });
}

fn key(event: &Event) -> Result<i64, DbError> {
    event
        .key
        .parse()
        .map_err(|_| DbError::Invalid(tr("Заметка не найдена", "Note not found")))
}

enum Change {
    Open(Vec<VideoNote>),
    Save { note: VideoNote, keep_picture: bool },
    Remove(i64),
}

fn update(db: &Db, event: &Event, video: i64, pos: i64, length: i64) -> Result<Change, DbError> {
    match event.op {
        NoteAction::Save => {
            let id = (!event.key.is_empty()).then(|| key(event)).transpose()?;
            let original = match id {
                Some(id) => db.note_time(video, id)?,
                None => pos,
            };
            // Preserve subsecond precision when only the text or attachment changed.
            let position = if event.time.trim() == clock(original) {
                original
            } else {
                let t = text::parse_time(&event.time).ok_or(DbError::Invalid(tr(
                    "Введите время в формате М:СС или Ч:ММ:СС",
                    "Enter a time as M:SS or H:MM:SS",
                )))?;
                if t >= length {
                    return Err(DbError::Invalid(tr(
                        "Укажите время в пределах видео",
                        "Choose a time within the video",
                    )));
                }
                t
            };
            let image = match &event.picture {
                Some(photo) => NoteImage::Replace {
                    data: &photo.data,
                    thumbnail: &photo.thumbnail,
                },
                None if event.has_picture => NoteImage::Keep,
                None => NoteImage::Remove,
            };
            let id = db.save_note(video, id, position, &event.body, image)?;
            // save_note trims text and uses a single blank for image-only
            // rows. Mirror the list query without re-reading any attachments.
            Ok(Change::Save {
                note: VideoNote {
                    id,
                    position_ms: position,
                    body: event.body.trim().to_owned(),
                    thumbnail: event.picture.as_ref().map(|p| p.thumbnail.clone()),
                },
                keep_picture: event.has_picture && event.picture.is_none(),
            })
        }
        NoteAction::Remove => {
            let id = key(event)?;
            db.delete_note(video, id)?;
            Ok(Change::Remove(id))
        }
        NoteAction::Open => db.notes(video).map(Change::Open),
        _ => unreachable!("only note list actions reach update"),
    }
}

impl Playback {
    pub fn note(&mut self, db: &Db, ui: &Weak<AppWindow>, event: Event) -> super::Result<Advance> {
        let Some(id) = self.catalog_anchor(event.serial) else {
            return Ok(Advance::Stay);
        };
        let (Some(item), Some(engine)) = (&mut self.current, &mut self.engine) else {
            return Ok(Advance::Stay);
        };
        if event.op == NoteAction::Open {
            item.resume_after_notes =
                !item.ended && matches!(engine.state(), State::Opening | State::Playing);
            if item.resume_after_notes {
                engine.set_paused(true);
            }
            if !item.ended {
                item.observe_time(engine.position_ms());
            }
            // Pin once: saving and editing must never use a later playback position.
            item.note_time = Some(item.position.max(0));
            item.changed = Instant::now();
            item.last_info = None;
        }
        let Some(pos) = item.note_time else {
            return Ok(Advance::Stay);
        };
        if event.op == NoteAction::Close {
            item.note_time = None;
            if std::mem::take(&mut item.resume_after_notes) && !item.ended {
                engine.set_paused(false);
                item.changed = Instant::now();
                item.last_info = None;
            }
            return Ok(Advance::Stay);
        }
        let length = item.length;
        if event.op == NoteAction::View {
            let image = key(&event)
                .and_then(|key| db.note_image(id, key))
                .ok()
                .and_then(|bytes| picture::decode(&bytes));
            send(ui, move |w| {
                if w.get_media_token().parse().ok() != Some(event.serial) || !w.get_taking_notes() {
                    return;
                }
                w.set_notes_busy(false);
                if let Some(image) = image {
                    w.global::<NoteTools>()
                        .set_enlarged(Image::from_rgba8(image));
                } else {
                    w.set_notes_error(
                        tr("Не удалось открыть изображение", "Couldn't open image").into(),
                    );
                }
            });
            return Ok(Advance::Stay);
        }
        if event.op == NoteAction::Jump {
            let target = key(&event)
                .and_then(|key| db.note_time(id, key))
                .ok()
                .and_then(|default| {
                    if event.time.is_empty() {
                        Some(default)
                    } else {
                        text::parse_time(&event.time).filter(|time| *time < length)
                    }
                });
            if let Some(target) = target
                && length > 0
            {
                let fraction = target as f32 / length as f32;
                item.resume_after_notes = false;
                send(ui, move |w| {
                    if w.get_media_token().parse().ok() == Some(event.serial) {
                        w.invoke_close_notes();
                    }
                });
                return self.command(db, PlayerAction::PlayAt, fraction);
            }
            send(ui, move |w| {
                if w.get_media_token().parse().ok() == Some(event.serial) && w.get_taking_notes() {
                    w.set_notes_busy(false);
                    w.set_notes_error(
                        tr(
                            "Переход к этому моменту недоступен",
                            "Can’t jump to this time",
                        )
                        .into(),
                    );
                }
            });
            return Ok(Advance::Stay);
        }
        let change = update(db, &event, id, pos, length);
        let error = change.as_ref().err().map(|e| match e {
            DbError::Invalid(reason) => *reason,
            DbError::Sql(_) => tr(
                "Не удалось обновить заметки. Повторите попытку.",
                "Couldn’t update your notes. Try again.",
            ),
        });
        send(ui, move |w| {
            if w.get_media_token().parse().ok() != Some(event.serial) || !w.get_taking_notes() {
                return;
            }
            w.set_notes_busy(false);
            w.set_note_time(clock(pos).into());
            w.set_notes_error(error.unwrap_or_default().into());
            if let Ok(change) = change {
                let model = w.get_video_notes();
                let notes = model.as_any().downcast_ref::<Notes>();
                match change {
                    Change::Open(rows) => w.set_video_notes(ModelRc::new(Notes::new(rows, length))),
                    Change::Save { note, keep_picture } => {
                        if let Some(notes) = notes {
                            notes.save(note, keep_picture);
                        } else {
                            w.set_video_notes(ModelRc::new(Notes::new(vec![note], length)));
                        }
                    }
                    Change::Remove(id) => {
                        if let Some(notes) = notes {
                            notes.remove(id);
                        }
                    }
                }
                if event.op == NoteAction::Save
                    || (event.op == NoteAction::Remove && w.get_editing_note() == event.key)
                {
                    w.set_notes_revision(w.get_notes_revision().wrapping_add(1));
                }
            }
        });
        Ok(Advance::Stay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::Temp;
    use local_video_library::volume;
    use std::{thread, time::Duration};

    #[test]
    fn timed_notes_manual_time_and_validation_keep_the_original_on_error() {
        let temp = Temp::new();
        let db = Db::open(&temp.path().join("notes.sqlite")).unwrap();
        let video = db.upsert_scanned_file("video.mp4", 9, 0).unwrap();
        let mut event = Event {
            serial: 1,
            op: NoteAction::Save,
            key: String::new(),
            body: "0:10 и 2:30".into(),
            time: "1:04".into(),
            has_picture: false,
            picture: None,
        };
        let Change::Save { note: saved, .. } = update(&db, &event, video, 3500, 180_000).unwrap()
        else {
            panic!()
        };
        assert_eq!(saved.position_ms, 64_000);
        event.key = saved.id.to_string();
        event.body = "Новый текст".into();
        for wrong in ["", "0:90", "3:00", "1:04:00"] {
            event.time = wrong.into();
            assert!(update(&db, &event, video, 3500, 180_000).is_err());
            assert_eq!(db.note_time(video, saved.id).unwrap(), 64_000);
            assert_eq!(db.notes(video).unwrap()[0].body, "0:10 и 2:30");
        }
        event.time = "0:07".into();
        update(&db, &event, video, 3500, 180_000).unwrap();
        assert_eq!(db.note_time(video, saved.id).unwrap(), 7_000);
    }

    #[test]
    fn timed_notes_changes_match_saved_rows_without_fetching_existing_images() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let video = db.upsert_scanned_file("clip.mp4", 9, 0).unwrap();
        let photo = Arc::new(picture::Picture {
            data: vec![1, 2, 3],
            thumbnail: vec![1, 1, 1, 2, 3, 255],
        });
        let mut event = Event {
            serial: 1,
            op: NoteAction::Save,
            key: String::new(),
            body: " ".into(),
            time: "0:03".into(),
            picture: Some(photo.clone()),
            has_picture: true,
        };
        let apply = |event: &Event| update(&db, event, video, 3501, 180_000);
        let Change::Save { note, keep_picture } = apply(&event).unwrap() else {
            panic!()
        };
        assert!(!keep_picture);
        assert_eq!(note.position_ms, 3501);
        assert!(note.body.is_empty());
        assert_eq!(note.thumbnail.unwrap(), photo.thumbnail);
        event.key = note.id.to_string();
        event.body = "  Важное  ".into();
        event.picture = None;
        let Change::Save { note, keep_picture } = apply(&event).unwrap() else {
            panic!()
        };
        assert!(keep_picture && note.thumbnail.is_none());
        assert_eq!(note.body, "Важное");
        assert_eq!(db.note_image(video, note.id).unwrap(), photo.data);
        event.op = NoteAction::Remove;
        assert!(matches!(apply(&event), Ok(Change::Remove(id)) if id == note.id));
        assert!(apply(&event).is_err());
        assert!(db.notes(video).unwrap().is_empty());
    }

    #[test]
    fn timed_notes_pause_jump_and_ignore_previous_playback_sessions() {
        let temp = Temp::new();
        let db = Db::open(&temp.path().join("notes.sqlite")).unwrap();
        let root = volume::save_root(temp.path()).unwrap();
        std::fs::write(
            temp.path().join("1.mp4"),
            include_bytes!("../../tests/fixtures/tones.mp4"),
        )
        .unwrap();
        let id = db.upsert_scanned_file("1.mp4", 8, 0).unwrap();
        let ui = Weak::default();
        let mut p = Playback {
            volume: Some(0),
            ..Default::default()
        };
        p.open(&db, Some(&root), None, &ui, id, Some(1700)).unwrap();
        let wait = |p: &mut Playback, state| {
            let from = Instant::now();
            loop {
                assert!(from.elapsed() < Duration::from_secs(8));
                p.tick(&db, &ui).unwrap();
                let item = p.current.as_ref().unwrap();
                if item.received_frame
                    && item.length > 0
                    && p.engine.as_ref().unwrap().state() == state
                {
                    break;
                }
                thread::sleep(Duration::from_millis(12));
            }
        };
        wait(&mut p, State::Playing);
        let serial = p.serial;
        let event = |op, key: &str| Event {
            serial,
            op,
            key: key.into(),
            body: "Мысль".into(),
            time: String::new(),
            picture: None,
            has_picture: false,
        };
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        wait(&mut p, State::Paused);
        let pinned = p.current.as_ref().unwrap().note_time.unwrap();
        p.note(
            &db,
            &ui,
            Event {
                time: clock(pinned),
                ..event(NoteAction::Save, "")
            },
        )
        .unwrap();
        assert_eq!(db.notes(id).unwrap()[0].position_ms, pinned);
        p.note(&db, &ui, event(NoteAction::Close, "")).unwrap();
        wait(&mut p, State::Playing);
        p.command(&db, PlayerAction::Toggle, 0.).unwrap();
        wait(&mut p, State::Paused);
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        p.note(&db, &ui, event(NoteAction::Close, "")).unwrap();
        assert_eq!(p.engine.as_ref().unwrap().state(), State::Paused);
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        let target = db.add_note(id, 3600, "Метка 0:02").unwrap();
        p.note(
            &db,
            &ui,
            Event {
                time: "0:02".into(),
                ..event(NoteAction::Jump, &target.to_string())
            },
        )
        .unwrap();
        assert_eq!(db.position(id).unwrap(), Some(2000));
        wait(&mut p, State::Playing);
        p.note(&db, &ui, event(NoteAction::Close, "")).unwrap();
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        wait(&mut p, State::Paused);
        p.note(&db, &ui, event(NoteAction::Jump, &target.to_string()))
            .unwrap();
        assert_eq!(db.position(id).unwrap(), Some(3600));
        wait(&mut p, State::Playing);
        p.open(&db, Some(&root), None, &ui, id, Some(0)).unwrap();
        p.note(&db, &ui, event(NoteAction::Remove, &target.to_string()))
            .unwrap();
        assert_eq!(db.notes(id).unwrap().len(), 2);
        p.close(&db, None, &ui).unwrap();
    }
}
