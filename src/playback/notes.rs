use super::{Advance, AppWindow, Db, Playback, PlayerAction, Request, State, Weak, clock, send};
use crate::{NoteAction, TimedNote};
use local_video_library::db::{DbError, VideoNote};
use local_video_library::locale::tr;
use slint::ComponentHandle;
use std::{sync::mpsc::Sender, time::Instant};

pub struct Event {
    serial: u64,
    op: NoteAction,
    key: String,
    body: String,
}

pub fn bind(w: &AppWindow, tx: Sender<Request>) {
    let ui = w.as_weak();
    w.on_note(move |op, key, body| {
        let Some(w) = ui.upgrade() else { return };
        let Ok(serial) = w.get_media_token().parse() else {
            return;
        };
        w.set_notes_busy(op != NoteAction::Close);
        w.set_notes_error(Default::default());
        let _ = tx.send(Request::Note(Event {
            serial,
            op,
            key: key.to_string(),
            body: body.to_string(),
        }));
    });
}

fn update(db: &Db, event: &Event, video: i64, pos: i64) -> Result<Vec<VideoNote>, DbError> {
    let key = || {
        event
            .key
            .parse::<i64>()
            .map_err(|_| DbError::Invalid(tr("Заметка не найдена", "Note not found")))
    };
    match event.op {
        NoteAction::Save if event.key.is_empty() => {
            db.add_note(video, pos, &event.body)?;
        }
        NoteAction::Save => db.edit_note(video, key()?, &event.body)?,
        NoteAction::Remove => db.delete_note(video, key()?)?,
        _ => {}
    }
    db.notes(video)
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
        let rows = update(db, &event, id, pos);
        let mut error = None;
        if let Err(e) = &rows {
            error = Some(match e {
                DbError::Invalid(reason) => *reason,
                DbError::Sql(_) => tr(
                    "Не удалось обновить заметки. Повторите попытку.",
                    "Couldn’t update your notes. Try again.",
                ),
            });
        } else if event.op == NoteAction::Jump {
            let key = event.key.parse::<i64>().ok();
            if let Some(target) = rows
                .as_ref()
                .ok()
                .and_then(|v| v.iter().find(|row| Some(row.id) == key))
                && item.length > 0
            {
                let fraction = target.position_ms as f32 / item.length as f32;
                item.resume_after_notes = false;
                send(ui, move |w| {
                    if w.get_media_token().parse().ok() == Some(event.serial) {
                        w.invoke_close_notes();
                    }
                });
                return self.command(db, PlayerAction::PlayAt, fraction);
            }
            error = Some(tr(
                "Переход к этому моменту недоступен",
                "Can’t jump to this time",
            ));
        }
        send(ui, move |w| {
            if w.get_media_token().parse().ok() != Some(event.serial) || !w.get_taking_notes() {
                return;
            }
            w.set_notes_busy(false);
            w.set_note_time(clock(pos).into());
            w.set_notes_error(error.unwrap_or_default().into());
            if let Ok(rows) = rows {
                let notes: Vec<_> = rows
                    .into_iter()
                    .map(|n| TimedNote {
                        key: n.id.to_string().into(),
                        time: clock(n.position_ms).into(),
                        body: n.body.into(),
                    })
                    .collect();
                w.set_video_notes(notes.as_slice().into());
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
        };
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        wait(&mut p, State::Paused);
        let pinned = p.current.as_ref().unwrap().note_time.unwrap();
        p.note(&db, &ui, event(NoteAction::Save, "")).unwrap();
        assert_eq!(db.notes(id).unwrap()[0].position_ms, pinned);
        p.note(&db, &ui, event(NoteAction::Close, "")).unwrap();
        wait(&mut p, State::Playing);
        p.command(&db, PlayerAction::Toggle, 0.).unwrap();
        wait(&mut p, State::Paused);
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        p.note(&db, &ui, event(NoteAction::Close, "")).unwrap();
        assert_eq!(p.engine.as_ref().unwrap().state(), State::Paused);
        p.note(&db, &ui, event(NoteAction::Open, "")).unwrap();
        let target = db.add_note(id, 3600, "Метка").unwrap();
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
