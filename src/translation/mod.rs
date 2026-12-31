//! Translation is scoped to one open video. Reading sources is local.
//! Only a separate, explicit submission may start a network request.
mod cache;
mod credentials;
mod maintenance;
pub use maintenance::start as maintenance;
mod disk;
mod dub;
mod vot;
mod yandex;
pub use dub::VOT_AUDIO;
pub use vot::public_url;

use crate::{AppWindow, Request};
use local_video_library::locale::tr;
use local_video_library::{
    db::SavedLibraryRoot,
    player::{FileIdentity, State, Track as PlayerTrack, VlcPlayer},
    scanner::{
        files::audio::{AudioExport, Destination},
        media_tools::MediaTools,
        subtitles::{self, Track},
    },
    volume::{self, VolumeStatus},
};
use slint::{ComponentHandle, SharedString, Weak, winit_030::WinitWindowAccessor};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};
use std::{cell::RefCell, rc::Rc};

type Token = Arc<AtomicBool>;
type Result<T> = std::result::Result<T, &'static str>;
pub const TRANSLATED: i32 = -2;

pub(crate) struct SelectedVideo<'a> {
    pub root: Option<&'a SavedLibraryRoot>,
    pub id: i64,
    pub relative: &'a str,
    pub identity: Option<&'a FileIdentity>,
}

pub(crate) fn remove_cached(
    base: &std::path::Path,
    root: &SavedLibraryRoot,
    card: &local_video_library::db::VideoCard,
    link: Option<String>,
    audio: bool,
    subs: bool,
) -> Result<usize> {
    use sha2::{Digest, Sha256};
    let cache = cache::Cache::open(base)?;
    let owner = cache::owner(root, card.id);
    // Previous releases used a source hash without a video prefix. Derive
    // only candidate keys for this exact file and its recorded public URL.
    let mut legacy = std::collections::HashSet::new();
    let mut add = |source: &str| {
        for from in ["en", "ru", "es", "fr", "de", "it", "zh", "ja", "ko", "ar"] {
            for to in ["ru", "en", "kk"] {
                legacy.insert(vot::hex(&Sha256::digest(format!("{source}:{from}:{to}"))));
            }
        }
    };
    if let Some(link) = link.as_deref().and_then(public_url) {
        add(&link);
    }
    if let VolumeStatus::Available(path) = volume::resolve_root_path(root)
        && let Ok(path) = local_video_library::player::resolve_video(&path, &card.rel_path)
        && let Ok(identity) = FileIdentity::read(&path)
        && identity.matches_catalog(card.size_bytes, card.mtime_unix)
    {
        for track in 0..64 {
            add(&disk::local_key(&path, &identity, track));
        }
    }
    cache.remove(
        |key| key.starts_with(&owner) || legacy.contains(key),
        audio,
        subs,
    )
}

pub enum Event {
    Inspect(bool),
    Export(AudioExport),
    Exported(Token, Result<String>),
    Submit(usize, String, String),
    Vot(vot::Query, Option<(usize, String, bool)>),
    VotProgress(Token, &'static str),
    VotReady(Token, Result<Box<vot::Reply>>),
    Cancel,
    Sources(Token, Result<Vec<Track>>, Option<disk::Source>),
    Progress(Token, usize, usize),
    Done(Token, Result<Track>),
}

pub fn bind(w: &AppWindow, tx: Sender<Request>) {
    let folder = Rc::new(RefCell::new(None));
    let reset = folder.clone();
    let read = tx.clone();
    let ui = w.as_weak();
    w.on_inspect_captions(move || {
        if let Some(window) = ui.upgrade() {
            let _ = read.send(Request::Translation(Event::Inspect(window.get_exporting())));
            reset.borrow_mut().take();
            window.set_export_folder(Default::default());
            window.set_folder_error(Default::default());
            window.set_sources(Default::default());
            window.set_disk_tracks(Default::default());
            window.set_translation_status(Default::default());
            window.set_translation_busy(true);
        }
    });
    let ui = w.as_weak();
    let selection = folder.clone();
    w.on_choose_export_folder(move |beside_video| {
        let Some(w) = ui.upgrade() else { return };
        if !w.get_exporting() || w.get_translation_busy() {
            return;
        }
        if beside_video {
            selection.borrow_mut().take();
            w.set_export_folder(Default::default());
            w.set_folder_error(Default::default());
            return;
        }
        let token = w.get_media_token();
        let Some(path) = w
            .window()
            .with_winit_window(crate::picker::native::folder)
            .flatten()
        else {
            return;
        };
        if !w.get_exporting() || token != w.get_media_token() {
            return;
        }
        match Destination::select(&path) {
            Ok(destination) => {
                *selection.borrow_mut() = Some(destination);
                w.set_export_folder(path.to_string_lossy().as_ref().into());
                w.set_folder_error(Default::default());
            }
            Err(_) => w.set_folder_error(
                tr(
                    "Выберите локальную папку с правом записи.",
                    "Choose a writable local folder.",
                )
                .into(),
            ),
        }
    });
    let send = tx.clone();
    w.on_export_audio(move |track, kbps| {
        let options = AudioExport {
            track: track as usize,
            mp3_kbps: (kbps != 0).then_some(kbps),
            folder: folder.borrow().clone(),
        };
        let _ = send.send(Request::Translation(Event::Export(options)));
    });
    maintenance::bind(w);
    let send = tx.clone();
    w.on_remove_vot(move |session, token, playing, audio, subs| {
        if audio || subs {
            let _ = send.send(Request::RemoveVot(
                session.parse().unwrap_or_default(),
                token.to_string(),
                playing,
                audio,
                subs,
            ));
        }
    });
    let send = tx.clone();
    w.on_translate_captions(move |source, lang, key| {
        let _ = send.send(Request::Translation(Event::Submit(
            source as usize,
            lang.trim().to_ascii_lowercase(),
            key.trim().to_owned(),
        )));
    });
    let submit = tx.clone();
    w.on_translate_link(move |link, from, to, mode| {
        let q = vot::Query {
            link: link.to_string(),
            from: from.to_string(),
            to: to.to_string(),
            mode,
        };
        let _ = submit.send(Request::Translation(Event::Vot(q, None)));
    });
    let submit = tx.clone();
    let ui = w.as_weak();
    w.on_translate_disk(move |track, from, to, mode, auth, remember| {
        let remember = remember
            && (!auth.trim().is_empty() || ui.upgrade().is_some_and(|w| w.get_disk_saved()));
        let q = vot::Query {
            link: String::new(),
            from: from.to_string(),
            to: to.to_string(),
            mode,
        };
        let _ = submit.send(Request::Translation(Event::Vot(
            q,
            Some((track as usize, auth.trim().to_owned(), remember)),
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
    disk: Option<disk::Source>,
    translated: Option<Track>,
    vot_subtitles: bool,
    pub active: bool,
    pub dub: dub::Dub,
    worker: Option<std::thread::JoinHandle<()>>,
    pub linked: Option<String>,
}

// Do not block playback on network cleanup when the modal is dismissed.
// Shutdown still waits for outstanding revocations, including a previous video.
static FINISHING: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());
pub(crate) fn track_removal(
    task: std::io::Result<std::thread::JoinHandle<()>>,
    ui: &Weak<AppWindow>,
) {
    if let Ok(task) = task {
        let mut jobs = FINISHING.lock().unwrap();
        jobs.retain(|job| !job.is_finished());
        jobs.push(task);
    } else {
        let _ = ui.upgrade_in_event_loop(|w| w.invoke_notice(vot::storage().into()));
    }
}
pub fn finish_background_jobs() {
    let jobs = std::mem::take(&mut *FINISHING.lock().unwrap());
    for job in jobs {
        let _ = job.join();
    }
    // A cancelled transfer may still post an urgent cleanup before it exits.
    maintenance::stop();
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
    selected: Option<&FileIdentity>,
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
    let selected = selected.ok_or_else(disk::invalid)?;
    let original = disk::selected_path(&path, relative, selected)?;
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
    if disk::selected_path(&path, relative, selected)? != original {
        return Err(disk::invalid());
    }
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
        if let Some(worker) = self.worker.take() {
            let mut jobs = FINISHING.lock().unwrap();
            jobs.retain(|job| !job.is_finished());
            jobs.push(worker);
        }
        self.sending = false;
        self.sources.clear();
        self.disk = None;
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
        selected: SelectedVideo<'_>,
    ) {
        match event {
            Event::Inspect(export) if self.job.is_none() => {
                self.resume = matches!(engine.state(), State::Playing | State::Opening);
                if self.resume {
                    engine.set_paused(true);
                }
                let token = Token::default();
                self.job = Some(token.clone());
                let (root, relative, selected) = (
                    selected.root.cloned(),
                    selected.relative.to_owned(),
                    selected.identity.cloned(),
                );
                status(
                    ui,
                    if export {
                        tr("Ищем аудиодорожки…", "Finding audio tracks…")
                    } else {
                        tr("Ищем текстовые дорожки…", "Finding text tracks…")
                    },
                    true,
                );
                if std::thread::Builder::new()
                    .spawn(move || {
                        let disk = disk::Source::inspect(
                            root.as_ref(),
                            &relative,
                            selected.as_ref(),
                            &token,
                        );
                        let result = if export {
                            if disk.is_none() {
                                Err(tr(
                                    "Нет доступной аудиодорожки.",
                                    "No audio track available.",
                                ))
                            } else {
                                Ok(Vec::new())
                            }
                        } else {
                            read_tracks(root, &relative, selected.as_ref(), &token)
                        };
                        let _ = tx.send(Request::Translation(Event::Sources(token, result, disk)));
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
            Event::Sources(token, result, disk) if self.current(&token) => {
                let tracks = disk.as_ref().map(|d| d.tracks.clone()).unwrap_or_default();
                self.disk = disk;
                let flag = token.clone();
                let _ = ui.upgrade_in_event_loop(move |w| {
                    if !flag.load(Ordering::Acquire) {
                        let labels = tracks
                            .into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>();
                        w.set_disk_tracks(labels.as_slice().into());
                    }
                });
                match result {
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
                }
            }
            Event::Export(options) if !self.sending && self.job.is_some() => {
                let Some(source) = self.disk.clone() else {
                    return;
                };
                let token = self.job.clone().unwrap();
                self.sending = true;
                status(
                    ui,
                    tr("Сохраняем аудиодорожку…", "Saving audio track…"),
                    true,
                );
                match std::thread::Builder::new()
                    .name("audio-export".into())
                    .spawn(move || {
                        let result = source.export(&options, &token);
                        let _ = tx.send(Request::Translation(Event::Exported(token, result)));
                    }) {
                    Ok(handle) => self.worker = Some(handle),
                    Err(_) => {
                        self.sending = false;
                        status(
                            ui,
                            tr("Не удалось начать экспорт.", "Could not start export."),
                            false,
                        );
                    }
                }
            }
            Event::Exported(token, result) if self.current(&token) => {
                self.sending = false;
                if let Some(worker) = self.worker.take() {
                    let _ = worker.join();
                }
                match result {
                    Err(msg) => status(ui, msg, false),
                    Ok(name) => {
                        self.close(engine);
                        let _ = ui.upgrade_in_event_loop(move |w| {
                            w.invoke_translation_done();
                            w.invoke_notice(
                                format!("{} · {name}", tr("Звук сохранён", "Audio saved")).into(),
                            );
                        });
                    }
                }
            }
            Event::Vot(q, local) if !self.sending && self.job.is_some() => {
                let remember = local.as_ref().is_some_and(|(_, _, save)| *save);
                let Some(root) = selected.root else {
                    status(ui, disk::invalid(), false);
                    return;
                };
                let owner = cache::owner(root, selected.id);
                let mut local = match local {
                    Some((track, auth, _)) => {
                        let Some(source) = self.disk.clone() else {
                            status(
                                ui,
                                tr("Нет доступной аудиодорожки.", "No audio track available."),
                                false,
                            );
                            return;
                        };
                        Some(disk::Submission {
                            source,
                            track,
                            auth,
                        })
                    }
                    None => None,
                };
                let warning = ui.clone();
                let token = self.job.clone().unwrap();
                let duration = engine.duration_ms();
                self.sending = true;
                status(ui, tr("Проверяем кэш VOT…", "Checking VOT cache…"), true);
                match std::thread::Builder::new()
                    .name("vot".into())
                    .spawn(move || {
                        let mut cleanup_auth = None;
                        let result = (|| -> Result<_> {
                            let paths = local_video_library::config::AppPaths::resolve()
                                .map_err(|_| vot::storage())?;
                            if let Some(submission) = local.as_mut() {
                                if submission.auth.is_empty() && remember {
                                    submission.auth = credentials::load()?.unwrap_or_default();
                                } else if !submission.auth.is_empty() && remember {
                                    disk::authorize(&submission.auth, &token)?;
                                    if token.load(Ordering::Acquire) {
                                        return Err(vot::cancelled());
                                    }
                                    credentials::save(&submission.auth)?;
                                }
                                if !submission.auth.is_empty() {
                                    cleanup_auth = Some(submission.auth.clone());
                                }
                            }
                            let reply = q.run_for(
                                &paths.data,
                                duration,
                                &token,
                                local,
                                &owner,
                                |message| {
                                    let _ = tx.send(Request::Translation(Event::VotProgress(
                                        token.clone(),
                                        message,
                                    )));
                                },
                            );
                            if let Some(auth) = cleanup_auth.as_ref()
                                && matches!(reply,Err(e) if e==disk::invalid_token())
                            {
                                if remember {
                                    credentials::reject(auth)?;
                                }
                                cleanup_auth = None;
                            }
                            if !disk::pending(&paths.data.join("vot-cache")) {
                                cleanup_auth = None;
                            }
                            reply.map(Box::new)
                        })();
                        if let Some(message) = disk::cleanup_notice(result.as_ref().err().copied())
                        {
                            let _ = warning
                                .upgrade_in_event_loop(move |w| w.invoke_notice(message.into()));
                        }
                        maintenance::post(maintenance::Work::Wake(cleanup_auth));
                        let _ = tx.send(Request::Translation(Event::VotReady(token, result)));
                    }) {
                    Ok(handle) => self.worker = Some(handle),
                    Err(_) => {
                        self.sending = false;
                        status(
                            ui,
                            tr("Не удалось запустить VOT.", "Could not start VOT."),
                            false,
                        );
                    }
                }
            }
            Event::VotProgress(token, msg) if self.current(&token) => {
                status(ui, msg, true);
            }
            Event::VotReady(token, result) if self.current(&token) => {
                self.sending = false;
                if let Some(worker) = self.worker.take() {
                    let _ = worker.join();
                }
                match result {
                    Err(msg) => status(ui, msg, false),
                    Ok(reply) => {
                        let reply = *reply;
                        let msg = if reply.partial && reply.voice.is_none() {
                            tr(
                                "Включены субтитры. Озвучка недоступна.",
                                "Subtitles on. No voice-over available.",
                            )
                        } else if reply.partial {
                            tr(
                                "Включена озвучка. Субтитры недоступны.",
                                "Voice-over on. No subtitles available.",
                            )
                        } else if reply.cached {
                            tr("VOT · Из кэша", "VOT · From cache")
                        } else {
                            tr("VOT · Перевод готов", "VOT · Translation ready")
                        };
                        if let Some(voice) = reply.voice {
                            self.dub.attach(voice, reply.label, engine);
                        } else {
                            self.dub.select(engine, false);
                            self.dub = Default::default();
                        }
                        if let Some(track) = reply.subtitles {
                            self.vot_subtitles = true;
                            self.translated = Some(track);
                            self.active = true;
                            engine.set_subtitle_track(-1);
                        } else if std::mem::take(&mut self.vot_subtitles) {
                            self.translated = None;
                            self.active = false;
                        }
                        self.linked = (!reply.link.is_empty()).then(|| reply.link.clone());
                        self.close(engine);
                        let _ = ui.upgrade_in_event_loop(move |w| {
                            if !reply.link.is_empty() {
                                w.set_vot_link(reply.link.into());
                            }
                            w.invoke_translation_done();
                            w.invoke_notice(msg.into());
                        });
                    }
                }
            }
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
                        self.vot_subtitles = false;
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

    pub fn remove_tracks(&mut self, engine: &mut VlcPlayer, audio: bool, subs: bool) {
        if audio {
            self.dub.select(engine, false);
            self.dub = Default::default();
        }
        if subs && std::mem::take(&mut self.vot_subtitles) {
            self.translated = None;
            self.active = false;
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
