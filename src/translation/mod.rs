//! Translation is scoped to one open video. Reading sources is local.
//! Only a separate, explicit submission may start a network request.
mod yandex;

use crate::{AppWindow, Request};
use local_video_library::locale::tr;
use local_video_library::{
    db::SavedLibraryRoot,
    player::{State, Track as PlayerTrack, VlcPlayer},
    scanner::{
        media_tools::MediaTools,
        subtitles::{self, Track},
    },
    volume::{self, VolumeStatus},
};
use slint::{ComponentHandle, SharedString, Weak};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};

type Token = Arc<AtomicBool>;
type Result<T> = std::result::Result<T, &'static str>;
pub const TRANSLATED: i32 = -2;

pub enum Event {
    Inspect,
    Submit(usize, String, String),
    Cancel,
    Sources(Token, Result<Vec<Track>>),
    Progress(Token, usize, usize),
    Done(Token, Result<Track>),
}

pub fn bind(w: &AppWindow, tx: Sender<Request>) {
    let read = tx.clone();
    let ui = w.as_weak();
    w.on_inspect_captions(move || {
        if let Some(window) = ui.upgrade() {
            window.set_sources(Default::default());
            window.set_translation_status(Default::default());
            window.set_translation_busy(true);
        }
        let _ = read.send(Request::Translation(Event::Inspect));
    });
    let send = tx.clone();
    w.on_translate_captions(move |source, lang, key| {
        let _ = send.send(Request::Translation(Event::Submit(
            source as usize,
            lang.trim().to_ascii_lowercase(),
            key.trim().to_owned(),
        )));
    });
    w.on_cancel_translation(move || {
        let _ = tx.send(Request::Translation(Event::Cancel));
    });
}

#[derive(Default)]
pub struct Session {
    job: Option<Token>,
    resume: bool,
    sending: bool,
    sources: Vec<Track>,
    translated: Option<Track>,
    pub active: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn status(ui: &Weak<AppWindow>, msg: impl Into<String>, busy: bool) {
    let msg = msg.into();
    let _ = ui.upgrade_in_event_loop(move |w| {
        w.set_translation_status(msg.into());
        w.set_translation_busy(busy);
    });
}

fn read_tracks(
    root: Option<SavedLibraryRoot>,
    relative: &str,
    token: &Token,
) -> Result<Vec<Track>> {
    // Do not overlap probes even when a dialog is closed and reopened quickly.
    static READER: Mutex<()> = Mutex::new(());
    let _guard = READER
        .lock()
        .map_err(|_| tr("Не удалось прочитать дорожки.", "Couldn’t read tracks."))?;
    let cancelled = || token.load(Ordering::Acquire);
    if cancelled() {
        return Err(tr("Чтение отменено.", "Reading cancelled."));
    }
    let Some(VolumeStatus::Available(path)) = root.as_ref().map(volume::resolve_root_path) else {
        return Err(tr("Диск недоступен.", "Drive unavailable."));
    };
    let tools = MediaTools::installed().map_err(|_| {
        tr(
            "Не найден FFprobe в составе Frame.",
            "FFprobe is missing from Frame.",
        )
    })?;
    let tracks = subtitles::read(&tools, &path, relative, &cancelled).map_err(|_| {
        tr(
            "Не удалось прочитать текстовые дорожки.",
            "Couldn’t read text tracks.",
        )
    })?;
    if tracks.is_empty() {
        return Err(tr(
            "Нет текстовых дорожек. Подойдёт и одноимённый SRT или VTT.",
            "No text tracks. You can also use an SRT or VTT file with the same name.",
        ));
    }
    Ok(tracks)
}

impl Session {
    pub fn prevent_resume(&mut self) {
        self.resume = false;
    }

    fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.store(true, Ordering::Release);
        }
        self.sending = false;
        self.sources.clear();
    }
    fn current(&self, token: &Token) -> bool {
        self.job.as_ref().is_some_and(|job| Arc::ptr_eq(job, token))
    }
    fn close(&mut self, engine: &mut VlcPlayer) {
        self.cancel();
        if std::mem::take(&mut self.resume) && engine.state() != State::Ended {
            engine.set_paused(false);
        }
    }

    pub fn handle(
        &mut self,
        event: Event,
        engine: &mut VlcPlayer,
        ui: &Weak<AppWindow>,
        tx: Sender<Request>,
        root: Option<&SavedLibraryRoot>,
        relative: &str,
    ) {
        match event {
            Event::Inspect if self.job.is_none() => {
                self.resume = matches!(engine.state(), State::Playing | State::Opening);
                if self.resume {
                    engine.set_paused(true);
                }
                let token = Token::default();
                self.job = Some(token.clone());
                let (root, relative) = (root.cloned(), relative.to_owned());
                status(
                    ui,
                    tr("Ищем текстовые дорожки…", "Finding text tracks…"),
                    true,
                );
                if std::thread::Builder::new()
                    .spawn(move || {
                        let result = read_tracks(root, &relative, &token);
                        let _ = tx.send(Request::Translation(Event::Sources(token, result)));
                    })
                    .is_err()
                {
                    status(
                        ui,
                        tr("Не удалось запустить чтение.", "Couldn’t start reading."),
                        false,
                    );
                }
            }
            Event::Sources(token, result) if self.current(&token) => match result {
                Err(msg) => status(ui, msg, false),
                Ok(tracks) => {
                    self.sources = tracks;
                    let labels = self
                        .sources
                        .iter()
                        .map(|t| {
                            let example = t.cues.first().map_or("", |cue| cue.text.as_str());
                            format!(
                                "{} · {} {}  —  {:.60}",
                                t.label,
                                t.cues.len(),
                                tr("репл.", "cues"),
                                example
                            )
                        })
                        .collect::<Vec<_>>();
                    let _ = ui.upgrade_in_event_loop(move |w| {
                        if token.load(Ordering::Acquire) {
                            return;
                        }
                        let labels = labels
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>();
                        w.set_sources(labels.as_slice().into());
                        w.set_translation_busy(false);
                        w.set_translation_status(Default::default());
                    });
                }
            },
            Event::Submit(index, language, key) if !self.sending => {
                let (Some(token), Some(source)) = (self.job.clone(), self.sources.get(index))
                else {
                    return;
                };
                let cues = source.cues.clone();
                self.sending = true;
                status(ui, tr("Начинаем перевод…", "Starting translation…"), true);
                if std::thread::Builder::new()
                    .spawn(move || {
                        let result = yandex::translate(cues, &language, &key, |done, total| {
                            !token.load(Ordering::Acquire)
                                && tx
                                    .send(Request::Translation(Event::Progress(
                                        token.clone(),
                                        done,
                                        total,
                                    )))
                                    .is_ok()
                        })
                        .map(|cues| Track {
                            label: format!(
                                "{} · {}",
                                tr("Яндекс", "Yandex"),
                                language.to_ascii_uppercase()
                            ),
                            cues,
                        });
                        let _ = tx.send(Request::Translation(Event::Done(token, result)));
                    })
                    .is_err()
                {
                    self.sending = false;
                    status(
                        ui,
                        tr(
                            "Не удалось запустить перевод.",
                            "Couldn’t start translation.",
                        ),
                        false,
                    );
                }
            }
            Event::Progress(token, done, total) if self.current(&token) => {
                status(
                    ui,
                    format!(
                        "{} · {done} {} {total}",
                        tr("Переводим субтитры", "Translating subtitles"),
                        tr("из", "of")
                    ),
                    true,
                );
            }
            Event::Done(token, result) if self.current(&token) => {
                self.sending = false;
                match result {
                    Err(msg) => status(ui, msg, false),
                    Ok(track) => {
                        self.translated = Some(track);
                        self.active = true;
                        if engine.subtitle_track() >= 0 {
                            engine.set_subtitle_track(-1);
                        }
                        self.close(engine);
                        let _ = ui.upgrade_in_event_loop(|w| w.invoke_translation_done());
                    }
                }
            }
            Event::Cancel => self.close(engine),
            _ => {}
        }
    }

    pub fn choice(&self) -> Option<PlayerTrack> {
        self.translated.as_ref().map(|track| PlayerTrack {
            id: TRANSLATED,
            name: track.label.clone(),
        })
    }
    pub fn caption(&self, position: i64) -> &str {
        let Some(track) = self.translated.as_ref().filter(|_| self.active) else {
            return "";
        };
        let end = track.cues.partition_point(|c| c.start <= position);
        track.cues[..end]
            .last()
            .filter(|cue| position < cue.end)
            .map_or("", |cue| cue.text.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_by_default_time_bound_seek_and_stale_responses() {
        let mut session = Session::default();
        assert!(!session.active && session.choice().is_none());
        let token = Token::default();
        session.job = Some(token.clone());
        assert!(session.current(&token));
        session.cancel();
        session.job = Some(Token::default());
        assert!(!session.current(&token) && token.load(Ordering::Acquire));
        session.translated = Some(Track {
            label: "RU".into(),
            cues: vec![
                subtitles::Cue {
                    start: 500,
                    end: 1500,
                    text: "Раз".into(),
                },
                subtitles::Cue {
                    start: 2000,
                    end: 3200,
                    text: "Два".into(),
                },
            ],
        });
        assert_eq!(session.caption(700), "");
        session.active = true;
        for (pos, text) in [
            (0, ""),
            (500, "Раз"),
            (1500, ""),
            (2400, "Два"),
            (3500, ""),
            (700, "Раз"),
        ] {
            assert_eq!(session.caption(pos), text);
        }
    }
}
