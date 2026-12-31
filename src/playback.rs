//! Runs on the library thread. SQLite and the LibVLC control API never run on
//! the GUI thread or on a VLC callback thread.
pub mod notes;
use super::{
    AppWindow, PlaybackInfo, PlaybackOptions, PlayerAction, Request,
    timeline::{self, Previews, clock},
    translation,
};
use local_video_library::locale::tr;
use local_video_library::{
    db::{Db, QueuePage, SavedLibraryRoot, VideoSettings},
    player::{self, NORMAL_RATE, RATES, State, Track, VlcPlayer},
    scanner::worker::IndexerController,
    volume::{self, VolumeStatus},
};
use slint::{ComponentHandle, Image, SharedString, Weak};
use std::{
    io,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
pub struct Playback {
    engine: Option<VlcPlayer>,
    frame_tx: Option<Sender<Request>>,
    // Keep the user's choice across media changes and trips to the library.
    // Do not change the system volume or store it on disk.
    volume: Option<i32>,
    current: Option<Item>,
    backdrop: crate::backdrop::Backdrop,
    compact: bool,
    viewport: Option<(u32, u32)>,
    pip: Option<(u32, u32)>,
    visible: bool,
    autoplay: bool,
    options: PlaybackOptions,
    deadline: Option<Instant>,
    translation: translation::Session,
    serial: u64,
}

struct Item {
    id: i64,
    relative: String,
    sharing: Option<crate::share::Selection>,
    queue_index: usize,
    next: Option<i64>,
    last_save: Instant,
    opened: Instant,
    changed: Instant,
    last_info: Option<Instant>,
    last_track_read: Option<Instant>,
    audio: Vec<Track>,
    subtitles: Vec<Track>,
    chapter_starts: Vec<i64>,
    chapters_read: bool,
    length: i64,
    previews: Previews,
    _sampler: timeline::Sampler,
    resume_after_scrub: bool,
    resume_after_notes: bool,
    note_time: Option<i64>,
    position: i64,
    seek_started: Option<Instant>,
    received_frame: bool,
    pending_volume: bool,
    pending_pause: Option<(State, Instant)>,
    paused: bool,
    ended: bool,
}

impl Item {
    // LibVLC processes seeks asynchronously. Closing or pausing immediately
    // after a seek must not overwrite the requested position with the old one.
    fn observe_time(&mut self, time: i64) {
        if self.seek_started.is_some_and(|start| {
            start.elapsed() < Duration::from_secs(1) && self.position.abs_diff(time) > 750
        }) {
            return;
        }
        if time > 0 {
            self.seek_started = None;
            self.position = time;
        }
    }
}

fn names(tracks: &[Track]) -> Vec<String> {
    tracks.iter().map(|t| t.name.clone()).collect()
}
fn index(tracks: &[Track], id: i32) -> i32 {
    tracks
        .iter()
        .position(|t| t.id == id)
        .map_or(-1, |i| i as i32)
}

fn send(ui: &Weak<AppWindow>, f: impl FnOnce(AppWindow) + Send + 'static) {
    let _ = ui.upgrade_in_event_loop(move |w| {
        if w.get_pip() {
            f(w.clone_strong());
            w.invoke_sync_mini();
        } else {
            f(w);
        }
    });
}

fn clear_picture(w: &AppWindow) {
    w.set_media_token(Default::default());
    w.set_player_key(Default::default());
    w.set_queue_index(-1);
    w.on_share(|| {});
    w.set_share_busy(false);
    w.set_video_notes(Default::default());
    w.set_notes_busy(false);
    w.set_notes_error(Default::default());
    w.set_caption(Default::default());
    w.set_sources(Default::default());
    w.set_translation_busy(false);
    w.set_translation_status(Default::default());
    w.set_has_frame(false);
    w.set_player_frame(Image::default());
    w.set_player_backdrop(Image::default());
}

impl Playback {
    pub fn new(tx: Sender<Request>) -> Self {
        Self {
            frame_tx: Some(tx),
            ..Self::default()
        }
    }

    // One deadline in the existing worker. A paused player with no timer
    // still blocks on recv(), with no background polling.
    pub fn timer_wait(&self) -> Option<Duration> {
        self.deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
    }

    fn publish_options(&self, ui: &Weak<AppWindow>) {
        let options = self.options.clone();
        send(ui, move |w| w.set_options(options));
    }

    pub fn configure(&mut self, ui: &Weak<AppWindow>, op: PlayerAction, value: f32) {
        let Some(p) = self.engine.as_mut() else {
            return;
        };
        match op {
            PlayerAction::Sleep => {
                let i = value as usize;
                let Some(&minutes) = [0, 10, 15, 20, 30, 45, 60, 0].get(i) else {
                    return;
                };
                self.options.sleep = i as i32;
                self.deadline =
                    (minutes > 0).then(|| Instant::now() + Duration::from_secs(60 * minutes));
            }
            PlayerAction::Balance | PlayerAction::Voice => {
                let level = if op == PlayerAction::Balance {
                    value != 0.
                } else {
                    self.options.balance
                };
                let voice = if op == PlayerAction::Voice {
                    value != 0.
                } else {
                    self.options.voice
                };
                if p.set_audio_effects(level, voice) {
                    self.options.balance = level;
                    self.options.voice = voice;
                } else {
                    p.set_audio_effects(self.options.balance, self.options.voice);
                    send(ui, |w| {
                        w.invoke_notice(
                            tr(
                                "Не удалось применить аудиофильтр",
                                "Couldn’t apply audio filter",
                            )
                            .into(),
                        )
                    });
                }
            }
            _ => return,
        }
        self.publish_options(ui);
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn set_viewport(&mut self, w: u32, h: u32) {
        self.viewport = Some((w, h));
        if let Some(player) = &self.engine {
            player.set_viewport(self.viewport);
        }
    }

    pub fn set_video_settings(&mut self, value: VideoSettings, ui: &Weak<AppWindow>) {
        self.options.quality = value.quality;
        self.options.sharpen = value.sharpen;
        if let Some(player) = &self.engine {
            player.set_quality(value.quality, value.sharpen);
            self.publish_options(ui);
        }
    }

    pub fn set_compact_output(&mut self, compact: bool) {
        self.compact = compact;
        if let Some(player) = &self.engine {
            player.set_compact_output(compact);
        }
    }

    pub fn set_pip_output(&mut self, pixels: Option<(u32, u32)>) {
        self.pip = pixels;
        if let Some(player) = &self.engine {
            player.set_pip_output(pixels);
        }
    }

    pub fn set_backdrop_needed(&mut self, needed: bool, ui: &Weak<AppWindow>) {
        if let Some(pixels) = self.backdrop.set_visible(needed) {
            send(ui, move |w| w.set_player_backdrop(Image::from_rgb8(pixels)));
        }
    }

    pub fn catalog_anchor(&self, serial: u64) -> Option<i64> {
        self.current
            .as_ref()
            .filter(|_| self.serial == serial)
            .map(|item| item.id)
    }

    pub fn current_id(&self) -> Option<i64> {
        self.current.as_ref().map(|item| item.id)
    }

    // Both views share one paged model. Seek from the playing video for
    // later pages so a long folder prefix is not scanned on every request.
    pub fn queue_query(&self, serial: u64, start: usize) -> Option<QueuePage> {
        let item = self.current.as_ref().filter(|_| self.serial == serial)?;
        let dir = item.relative.rsplit_once('/').map_or("", |(dir, _)| dir);
        Some(QueuePage {
            id: item.id,
            index: item.queue_index,
            has_next: item.next.is_some(),
            dir: dir.into(),
            start,
            limit: crate::cards::PAGE,
        })
    }

    #[cfg(test)]
    fn queue_page(
        &self,
        db: &Db,
        serial: u64,
        start: usize,
    ) -> Result<Option<Vec<local_video_library::db::VideoCard>>> {
        Ok(self
            .queue_query(serial, start)
            .map(|q| q.read(db))
            .transpose()?)
    }

    pub fn choose_following(&mut self, db: &Db, serial: u64, id: i64) -> Result<Advance> {
        if self.catalog_anchor(serial).is_none() {
            return Ok(Advance::Stay);
        }
        self.save(db)?;
        Ok(Advance::Play(id, None))
    }

    pub fn remove_vot(&mut self, id: i64, audio: bool, subs: bool) {
        if let (Some(item), Some(p)) = (&mut self.current, &mut self.engine)
            && item.id == id
        {
            self.translation.remove_tracks(p, audio, subs);
            item.last_info = None;
            item.last_track_read = None;
            item.changed = Instant::now();
        }
    }

    pub fn translate(
        &mut self,
        event: translation::Event,
        db: &Db,
        root: Option<&SavedLibraryRoot>,
        ui: &Weak<AppWindow>,
        tx: std::sync::mpsc::Sender<Request>,
    ) {
        let (Some(item), Some(p)) = (&mut self.current, &mut self.engine) else {
            return;
        };
        let selected = translation::SelectedVideo {
            id: item.id,
            root,
            relative: &item.relative,
            identity: item.sharing.as_ref().map(crate::share::Selection::identity),
        };
        self.translation.handle(event, p, ui, tx, selected);
        if let Some(link) = self.translation.linked.take() {
            let _ = db.remember_video_source(item.id, &link);
        }
        item.changed = Instant::now();
        item.last_info = None;
        item.last_track_read = None;
    }

    pub fn ticking(&self) -> bool {
        self.current.as_ref().is_some_and(|item| {
            !item.ended && (!item.paused || item.changed.elapsed() < Duration::from_millis(650))
        })
    }

    pub fn state_wait(&self) -> Option<Duration> {
        // VLC can acknowledge pause/resume just after set_pause returns.
        // While awaiting it, don't defer the controls until the next picture.
        self.ticking().then(|| {
            if self
                .current
                .as_ref()
                .is_some_and(|item| item.pending_pause.is_some())
            {
                Duration::from_millis(4)
            } else {
                Duration::from_millis(125)
            }
        })
    }

    pub fn open(
        &mut self,
        db: &Db,
        root: Option<&SavedLibraryRoot>,
        worker: Option<&IndexerController>,
        ui: &Weak<AppWindow>,
        id: i64,
        restart: Option<i64>,
    ) -> Result<()> {
        if restart.is_none() || self.current.as_ref().is_none_or(|item| item.id != id) {
            if let Some(p) = &mut self.engine {
                self.translation.dub.select(p, false);
            }
            self.translation = Default::default();
        }
        self.translation.dub.reset();
        self.visible = true;
        self.backdrop.clear_picture();
        let video = db
            .video_card(id)?
            .ok_or_else(|| io::Error::other("Нет записи видео"))?;
        let next = db.next_video_in_folder(id)?;
        let queue_index = db.preceding_count(id)?;
        let remaining = if next.is_some() {
            db.following_count(id)?
        } else {
            0
        };
        self.serial = self.serial.wrapping_add(1);
        let serial = self.serial;
        let title = video.title;
        let previews = Previews::default();
        let preview_reader = previews.clone();
        let volume = self.volume.unwrap_or(100);
        let public_url = db
            .video_source(id)
            .ok()
            .flatten()
            .as_deref()
            .and_then(translation::public_url)
            .unwrap_or_default();
        send(ui, move |w| {
            w.set_vot_link(public_url.into());
            w.on_preview(move |seconds, tolerance, _revision| {
                preview_reader.lookup((seconds * 1000.).round() as i64, (tolerance * 1000.) as u64)
            });
            w.set_chapters(Default::default());
            w.set_player_title(title.into());
            w.set_has_next(next.is_some());
            w.set_has_previous(queue_index > 0);
            w.set_player_error("".into());
            clear_picture(&w);
            w.set_player_key(id.to_string().into());
            w.set_queue_index(queue_index as i32);
            crate::cards::Cards::with_following(&w, |m| {
                m.reset(serial, queue_index + 1 + remaining)
            });
            w.set_media_token(serial.to_string().into());
            w.set_audio_tracks(Default::default());
            w.set_subtitle_tracks(Default::default());
            w.set_playback(PlaybackInfo {
                duration: clock(video.duration_ms.unwrap_or_default()).into(),
                elapsed: clock(0).into(),
                volume,
                rate: NORMAL_RATE,
                ..Default::default()
            });
            w.invoke_show_player();
        });
        if let Some(worker) = worker
            && !worker.pause_for_playback(Duration::from_secs(5))
        {
            return Err(io::Error::other("Индексация ещё не остановлена").into());
        }
        let Some(VolumeStatus::Available(path)) = root.map(volume::resolve_root_path) else {
            return Err(io::Error::other("Диск отключён").into());
        };
        let source = player::resolve_video(&path, &video.rel_path)?;
        // A replay or a seek that reopens the same media is not a new file
        // selection. Preserve the earlier identity even if the name was reused.
        let sharing = if let Some(item) = self
            .current
            .as_ref()
            .filter(|item| restart.is_some() && item.id == id)
        {
            item.sharing.clone()
        } else {
            root.cloned().and_then(|saved| {
                crate::share::Selection::new(
                    saved,
                    video.rel_path.clone(),
                    source.clone(),
                    video.size_bytes,
                    video.mtime_unix,
                )
            })
        };
        let media =
            player::PreparedMedia::prepare(&source)?.with_catalog_duration(video.duration_ms);
        let position = restart
            .or(video.position_ms)
            .filter(|ms| *ms > 0 && video.duration_ms.is_none_or(|d| d <= 0 || *ms < d))
            .unwrap_or_default();
        if self.engine.is_none() {
            let mut player = VlcPlayer::new()?;
            player.set_viewport(self.viewport);
            player.set_quality(self.options.quality, self.options.sharpen);
            player.set_compact_output(self.compact);
            player.set_pip_output(self.pip);
            if let Some(tx) = self.frame_tx.clone() {
                player.on_frame_ready(move || {
                    let _ = tx.send(Request::FrameReady);
                });
            }
            if let Some(level) = self.volume {
                player.set_volume(level);
            }
            (self.options.can_balance, self.options.can_voice) = player.audio_features();
            if (self.options.balance || self.options.voice)
                && !player.set_audio_effects(self.options.balance, self.options.voice)
            {
                self.options.balance = false;
                self.options.voice = false;
                player.set_audio_effects(false, false);
            }
            self.engine = Some(player);
        }
        let engine = self.engine.as_mut().unwrap();
        engine.open_prepared(media, position)?;
        let selected = sharing.clone();
        send(ui, move |w| {
            if w.get_media_token().parse::<u64>() == Ok(serial) {
                crate::share::bind(&w, selected);
            }
        });
        if self.translation.dub.level().is_some() {
            self.translation.dub.select(engine, true);
        }
        self.publish_options(ui);
        let now = Instant::now();
        self.current = Some(Item {
            id,
            relative: video.rel_path,
            sharing,
            queue_index: queue_index as usize,
            next,
            position,
            seek_started: (position > 0).then_some(now),
            last_save: now,
            opened: now,
            changed: now,
            last_info: None,
            last_track_read: None,
            audio: vec![],
            subtitles: vec![],
            chapter_starts: vec![],
            chapters_read: false,
            length: video.duration_ms.unwrap_or_default(),
            _sampler: timeline::Sampler::bind(source, previews.clone(), ui),
            resume_after_scrub: false,
            resume_after_notes: false,
            note_time: None,
            previews,
            received_frame: false,
            pending_volume: self.volume.is_some(),
            pending_pause: None,
            paused: false,
            ended: false,
        });
        Ok(())
    }

    fn save(&mut self, db: &Db) -> Result<()> {
        if let (Some(item), Some(p)) = (&mut self.current, &self.engine) {
            if item.ended {
                return Ok(());
            }
            item.observe_time(p.position_ms());
            if item.received_frame && p.is_ended() {
                db.clear_position(item.id)?;
            } else if item.received_frame && item.position > 0 {
                db.save_position(item.id, item.position)?;
            }
            item.last_save = Instant::now();
        }
        Ok(())
    }

    pub fn command(&mut self, db: &Db, op: PlayerAction, value: f32) -> Result<Advance> {
        if op == PlayerAction::Autoplay {
            self.autoplay = value != 0.;
            return Ok(Advance::Stay);
        }
        let (Some(item), Some(engine)) = (&mut self.current, &mut self.engine) else {
            return Ok(Advance::Stay);
        };
        item.changed = Instant::now();
        item.last_info = None;
        match op {
            PlayerAction::Next | PlayerAction::Previous => {
                let next = if op == PlayerAction::Next {
                    item.next
                } else {
                    db.previous_video_in_folder(item.id)?
                };
                self.save(db)?;
                if next.is_some() {
                    self.current = None;
                }
                return Ok(next.map_or(Advance::Stay, |id| Advance::Play(id, None)));
            }
            PlayerAction::Toggle if item.ended => return Ok(Advance::Play(item.id, Some(0))),
            PlayerAction::Toggle => {
                let pause = match (item.pending_pause, engine.state()) {
                    (Some((pending, _)), _) => pending == State::Playing,
                    (_, State::Playing) => true,
                    (_, State::Paused) => false,
                    _ => return Ok(Advance::Stay),
                };
                engine.set_paused(pause);
                let expected = if pause { State::Paused } else { State::Playing };
                item.pending_pause = Some((expected, Instant::now()));
                // tick saves progress once the pause is acknowledged.
            }
            PlayerAction::Step if !item.paused || item.ended => {}
            PlayerAction::Step if value > 0. => engine.next_frame(),
            PlayerAction::BeginScrub => {
                if !item.ended && engine.state() == State::Playing {
                    item.resume_after_scrub = true;
                    engine.set_paused(true);
                }
            }
            PlayerAction::CancelScrub => {
                if std::mem::take(&mut item.resume_after_scrub) && !item.ended {
                    engine.set_paused(false);
                }
            }
            PlayerAction::Seek | PlayerAction::PlayAt | PlayerAction::Skip | PlayerAction::Step => {
                let len = if item.ended {
                    item.length
                } else {
                    engine.duration_ms()
                };
                if len > 0 {
                    let time = if matches!(op, PlayerAction::Seek | PlayerAction::PlayAt) {
                        (value.clamp(0., 1.) as f64 * len as f64).round() as i64
                    } else if op == PlayerAction::Step {
                        let Some(interval) = engine.nominal_frame_ms() else {
                            return Ok(Advance::Stay);
                        };
                        item.position.saturating_sub(interval)
                    } else {
                        if !item.ended {
                            item.observe_time(engine.position_ms());
                        }
                        item.position.saturating_add((value * 1000.) as i64)
                    };
                    let pos = time.clamp(0, len.saturating_sub(1));
                    if item.ended {
                        return Ok(Advance::Play(item.id, Some(pos)));
                    }
                    self.translation.dub.reset();
                    engine.seek_ms(pos);
                    if op == PlayerAction::PlayAt {
                        item.resume_after_scrub = false;
                        engine.set_paused(false);
                    }
                    item.position = pos;
                    item.seek_started = Some(Instant::now());
                    if pos == 0 {
                        db.clear_position(item.id)?
                    } else {
                        db.save_position(item.id, pos)?
                    }
                    item.last_save = Instant::now();
                }
            }
            PlayerAction::Volume => {
                let level = (value as i32).clamp(0, 100);
                self.volume = Some(level);
                item.pending_volume = !self.translation.dub.set_volume(engine, level);
            }
            PlayerAction::Speed => {
                if let Some(rate) = RATES.get(value as usize) {
                    engine.set_rate(*rate);
                }
            }
            PlayerAction::Audio => {
                if let Some(t) = item.audio.get(value as usize) {
                    let vot = t.id == translation::VOT_AUDIO;
                    self.translation.dub.select(engine, vot);
                    if !vot {
                        engine.set_audio_track(t.id);
                    }
                }
            }
            PlayerAction::Subtitles => {
                if let Some(t) = item.subtitles.get(value as usize) {
                    self.translation.active = t.id == translation::TRANSLATED;
                    engine.set_subtitle_track(if self.translation.active { -1 } else { t.id });
                    item.last_info = None;
                }
            }
            PlayerAction::Back
            | PlayerAction::Fullscreen
            | PlayerAction::Sleep
            | PlayerAction::Balance
            | PlayerAction::Voice
            | PlayerAction::Quality
            | PlayerAction::Sharpen
            | PlayerAction::Dock
            | PlayerAction::Pip
            | PlayerAction::Autoplay => {}
        }
        Ok(Advance::Stay)
    }

    pub fn tick(&mut self, db: &Db, ui: &Weak<AppWindow>) -> Result<Advance> {
        let expired = self.deadline.is_some_and(|d| Instant::now() >= d);
        if expired {
            self.deadline = None;
            self.options.sleep = 0;
            self.publish_options(ui);
        }
        let (Some(item), Some(p)) = (&mut self.current, &mut self.engine) else {
            return Ok(Advance::Stay);
        };
        if item.ended {
            return Ok(Advance::Stay);
        }
        let state = p.state();
        if let Some((expected, sent)) = item.pending_pause
            && (state == expected || sent.elapsed() >= Duration::from_millis(200))
        {
            item.pending_pause = None;
        }
        if expired {
            self.translation.prevent_resume();
            item.resume_after_notes = false;
            item.resume_after_scrub = false;
            if matches!(state, State::Opening | State::Playing) {
                p.set_paused(true);
                item.last_info = None;
                item.changed = Instant::now();
                send(ui, |w| {
                    w.invoke_notice(
                        tr(
                            "Видео приостановлено по таймеру",
                            "Sleep timer paused the video",
                        )
                        .into(),
                    )
                });
            }
        }
        if state == State::Failed
            || (!item.received_frame && item.opened.elapsed() > Duration::from_secs(15))
        {
            return Err(io::Error::other("Не удалось декодировать видео").into());
        }
        // Never allow an unbounded queue of decoded buffers if Slint is busy.
        if let Some((frame, delivery)) = p.take_frame_for_ui() {
            if !item.received_frame {
                // Publish controls together with the first picture instead
                // of waiting for the next periodic progress update.
                item.last_info = None;
                item.received_frame = true;
            }
            if item.seek_started.is_none() {
                item.previews.remember(&frame, item.position, item.length);
            }
            let backdrop = self.backdrop.for_frame(&frame);
            send(ui, move |w| {
                if let Some(pixels) = backdrop {
                    w.set_player_backdrop(Image::from_rgb8(pixels));
                }
                w.set_player_frame(Image::from_rgba8(frame));
                w.set_has_frame(true);
                drop(delivery);
            });
        }
        if state == State::Ended {
            self.translation.dub.reset();
            if !item.received_frame {
                return Err(io::Error::other("Нет видеокадров").into());
            }
            db.clear_position(item.id)?;
            if let Some(id) = item
                .next
                .filter(|_| self.autoplay && !expired && self.options.sleep != 7)
            {
                self.current = None;
                return Ok(Advance::Play(id, None));
            }
            self.deadline = None;
            self.options.sleep = 0;
            // Keep the frame and window around without polling a stopped VLC
            // player. Replay and seek reopen the validated file on demand.
            item.ended = true;
            item.paused = true;
            item.length = item.length.max(p.duration_ms()).max(item.position);
            item.position = item.length;
            let length = item.length;
            self.publish_options(ui);
            send(ui, move |w| {
                w.set_caption(Default::default());
                let mut info = w.get_playback();
                info.ended = true;
                info.playing = false;
                info.paused = true;
                info.fraction = 1.;
                info.elapsed = clock(length).into();
                info.duration = info.elapsed.clone();
                info.seconds = length as f32 / 1000.;
                w.set_playback(info);
            });
            return Ok(Advance::Stay);
        }
        let paused = state == State::Paused;
        let pausing = paused && !item.paused;
        if item
            .last_info
            .is_some_and(|t| t.elapsed() < Duration::from_millis(125))
            && paused == item.paused
        {
            return Ok(Advance::Stay);
        }
        item.paused = paused;
        item.last_info = Some(Instant::now());
        item.observe_time(p.position_ms());
        let length = p.duration_ms().max(0);
        item.length = length;
        if !item.chapters_read
            && item.received_frame
            && length > 0
            && matches!(state, State::Playing | State::Paused)
        {
            item.chapters_read = true;
            let chapters = timeline::normalize(p.chapters(), length);
            item.chapter_starts = chapters.iter().map(|chapter| chapter.start_ms).collect();
            if !chapters.is_empty() {
                send(ui, move |w| {
                    let cues = timeline::cues(chapters, length);
                    w.set_chapters(cues.as_slice().into());
                });
            }
        }
        if matches!(state, State::Playing | State::Paused)
            && (item
                .last_track_read
                .is_none_or(|at| at.elapsed() > Duration::from_secs(1))
                || item.audio.is_empty() && item.opened.elapsed().as_secs() < 2)
        {
            item.last_track_read = Some(Instant::now());
            let mut audio = p.audio_tracks();
            self.translation.dub.tracks(&mut audio);
            let mut subtitles = p.subtitle_tracks();
            if let Some(track) = self.translation.choice() {
                if self.translation.active && p.subtitle_track() >= 0 {
                    p.set_subtitle_track(-1);
                }
                subtitles.push(track);
            }
            if audio != item.audio || subtitles != item.subtitles {
                item.audio = audio;
                item.subtitles = subtitles;
                let (a, s) = (names(&item.audio), names(&item.subtitles));
                send(ui, move |w| {
                    w.set_audio_tracks(
                        a.into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>()
                            .as_slice()
                            .into(),
                    );
                    w.set_subtitle_tracks(
                        s.into_iter()
                            .map(SharedString::from)
                            .collect::<Vec<_>>()
                            .as_slice()
                            .into(),
                    );
                });
            }
        }
        if !self
            .translation
            .dub
            .follow(p, item.position, state == State::Playing && !expired)
        {
            self.translation.dub.select(p, false);
            send(ui, |w| {
                w.invoke_notice(
                    tr(
                        "Не удалось воспроизвести озвучку VOT.",
                        "Could not play VOT voice-over.",
                    )
                    .into(),
                )
            });
        }
        let actual = self.translation.dub.level().unwrap_or_else(|| p.volume());
        let mut volume = if actual < 0 {
            // LibVLC returns -1 while the output is unavailable, e.g. on
            // a track change. That does not mean the user muted the player.
            self.volume.unwrap_or(100)
        } else {
            actual.min(100)
        };
        if item.pending_volume
            && actual >= 0
            && let Some(level) = self.volume
        {
            if actual == level || self.translation.dub.set_volume(p, level) {
                volume = level;
                item.pending_volume = false;
            } else if item.received_frame && item.changed.elapsed() > Duration::from_secs(2) {
                item.pending_volume = false;
            }
        }
        let rate = RATES
            .iter()
            .position(|v| (*v - p.rate()).abs() < 0.01)
            .map_or(NORMAL_RATE, |i| i as i32);
        let audio = index(
            &item.audio,
            if self.translation.dub.level().is_some() {
                translation::VOT_AUDIO
            } else {
                p.audio_track()
            },
        );
        let subtitle = index(
            &item.subtitles,
            if self.translation.active {
                translation::TRANSLATED
            } else {
                p.subtitle_track()
            },
        );
        let caption = if self.translation.active {
            self.translation.caption(item.position).to_owned()
        } else {
            p.caption(item.position)
        };
        let position = item.position;
        let chapter = item
            .chapter_starts
            .partition_point(|start| *start <= position) as i32
            - 1;
        send(ui, move |w| {
            if w.get_caption().as_str() != caption {
                w.set_caption(caption.into());
            }
            w.set_playback(PlaybackInfo {
                elapsed: clock(position).into(),
                duration: clock(length).into(),
                seconds: length as f32 / 1000.,
                chapter,
                fraction: if length > 0 {
                    (position as f32 / length as f32).clamp(0., 1.)
                } else {
                    0.
                },
                playing: state == State::Playing,
                paused,
                ended: false,
                volume,
                rate,
                audio,
                subtitle,
            })
        });
        if pausing || (!paused && item.last_save.elapsed() >= Duration::from_secs(3)) {
            self.save(db)?;
        }
        Ok(Advance::Stay)
    }

    pub fn failed(&mut self, db: &Db, worker: Option<&IndexerController>, ui: &Weak<AppWindow>) {
        let _ = self.stop(db, worker);
        self.visible = true;
        send(ui, |w| {
            w.on_preview(|_, _, _| Image::default());
            w.on_request_samples(|_, _, _, _| {});
            w.set_chapters(Default::default());
            w.set_player_error(
                tr(
                    "Не удалось открыть видео. Проверьте файл и подключение диска.",
                    "Couldn’t open video. Check the file and drive connection.",
                )
                .into(),
            );
            w.set_has_next(false);
            w.set_has_previous(false);
            w.set_playback(Default::default());
            crate::cards::Cards::with_following(&w, |m| m.reset(0, 0));
            clear_picture(&w);
            w.invoke_show_player();
        });
    }

    fn stop(&mut self, db: &Db, worker: Option<&IndexerController>) -> Result<()> {
        let saved = self.save(db);
        self.current = None;
        self.backdrop.clear_picture();
        self.options.sleep = 0;
        self.deadline = None;
        self.translation = Default::default();
        self.engine.take();
        self.visible = false;
        if let Some(worker) = worker {
            worker.set_player_active(false);
        }
        saved
    }

    pub fn close(
        &mut self,
        db: &Db,
        worker: Option<&IndexerController>,
        ui: &Weak<AppWindow>,
    ) -> Result<()> {
        let result = self.stop(db, worker);
        send(ui, |w| {
            w.on_preview(|_, _, _| Image::default());
            w.on_request_samples(|_, _, _, _| {});
            w.set_chapters(Default::default());
            clear_picture(&w);
            crate::cards::Cards::with_following(&w, |m| m.reset(0, 0));
            w.invoke_hide_player();
        });
        result
    }
}
pub enum Advance {
    Stay,
    Play(i64, Option<i64>),
    Close,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common;
    use std::{fs, thread};

    #[test]
    fn player_card_pages_include_previous_and_current_and_reject_stale_requests() {
        let temp = common::Temp::new();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let root = volume::save_root(temp.path()).unwrap();
        let dir = temp.path().join("Сезон");
        fs::create_dir(&dir).unwrap();
        let ids: Vec<_> = (0..206)
            .rev()
            .map(|n| {
                db.upsert_scanned_file(&format!("Сезон/{n}.mp4"), 8, 0)
                    .unwrap()
            })
            .rev()
            .collect();
        db.upsert_scanned_file("Другое/100.mp4", 8, 0).unwrap();
        for name in ["99.mp4", "100.mp4"] {
            fs::write(
                dir.join(name),
                include_bytes!("../tests/fixtures/tones.mp4"),
            )
            .unwrap();
        }
        let ui = Weak::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut p = Playback {
            volume: Some(0),
            ..Playback::new(tx)
        };
        p.open(&db, Some(&root), None, &ui, ids[100], Some(2000))
            .unwrap();
        let serial = p.serial;
        assert_eq!(p.current.as_ref().unwrap().queue_index, 100);
        let pages = [0, 100, 200]
            .into_iter()
            .flat_map(|start| {
                p.queue_page(&db, serial, start)
                    .unwrap()
                    .unwrap()
                    .into_iter()
                    .map(|v| v.id)
            })
            .collect::<Vec<_>>();
        assert_eq!(pages, ids);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(8)),
            Ok(Request::FrameReady)
        ));
        assert!(matches!(p.tick(&db, &ui).unwrap(), Advance::Stay));
        assert!(p.current.as_ref().unwrap().received_frame);
        let Advance::Play(previous, position) = p.choose_following(&db, serial, ids[99]).unwrap()
        else {
            panic!("previous queue entry was not selected");
        };
        assert!(db.position(ids[100]).unwrap().is_some());
        p.open(&db, Some(&root), None, &ui, previous, position)
            .unwrap();
        assert!(p.queue_page(&db, serial, 0).unwrap().is_none());
        assert_eq!(p.current.as_ref().unwrap().queue_index, 99);
        assert_eq!(
            p.queue_page(&db, p.serial, 100).unwrap().unwrap()[0].id,
            ids[100]
        );
        p.close(&db, None, &ui).unwrap();
    }

    #[test]
    fn sleep_timer_pauses_only_once_and_end_timer_overrides_autoplay() {
        let temp = common::Temp::new();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let root = volume::save_root(temp.path()).unwrap();
        fs::write(
            temp.path().join("1.mp4"),
            include_bytes!("../tests/fixtures/tones.mp4"),
        )
        .unwrap();
        let id = db.upsert_scanned_file("1.mp4", 8, 0).unwrap();
        db.upsert_scanned_file("2.mp4", 8, 0).unwrap();
        let ui = Weak::default();
        let mut p = Playback {
            volume: Some(0),
            autoplay: true,
            ..Default::default()
        };
        p.open(&db, Some(&root), None, &ui, id, Some(1000)).unwrap();
        let wait = |p: &mut Playback, state| {
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < Duration::from_secs(10));
                assert!(matches!(p.tick(&db, &ui).unwrap(), Advance::Stay));
                let item = p.current.as_ref().unwrap();
                if item.received_frame
                    && p.engine.as_ref().unwrap().state() == state
                    && (state != State::Ended || item.ended)
                    && (state != State::Paused || item.paused)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(12));
            }
        };
        wait(&mut p, State::Playing);
        for (i, minutes) in [10, 15, 20, 30, 45, 60].into_iter().enumerate() {
            p.configure(&ui, PlayerAction::Sleep, (i + 1) as f32);
            assert!(p.timer_wait().unwrap().as_secs().abs_diff(minutes * 60) <= 1);
        }
        p.configure(&ui, PlayerAction::Sleep, 0.);
        assert!(p.timer_wait().is_none());
        p.configure(&ui, PlayerAction::Sleep, 1.);
        p.deadline = Some(Instant::now());
        wait(&mut p, State::Paused);
        assert!(p.timer_wait().is_none());
        assert_eq!(p.options.sleep, 0);
        assert!(db.position(id).unwrap().is_some());
        p.current.as_mut().unwrap().resume_after_notes = true;
        p.deadline = Some(Instant::now());
        p.tick(&db, &ui).unwrap();
        assert!(!p.current.as_ref().unwrap().resume_after_notes);
        assert_eq!(p.engine.as_ref().unwrap().state(), State::Paused);
        p.configure(&ui, PlayerAction::Sleep, 7.);
        p.command(&db, PlayerAction::PlayAt, 0.82).unwrap();
        wait(&mut p, State::Ended);
        assert_eq!(p.options.sleep, 0);
        assert!(p.autoplay && p.visible() && !p.ticking());
        assert_eq!(db.position(id).unwrap(), None);
        p.close(&db, None, &ui).unwrap();
    }

    #[test]
    fn precise_seek_cancel_restores_pause_and_only_play_at_saves_the_target() {
        let temp = common::Temp::new();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let root = volume::save_root(temp.path()).unwrap();
        fs::write(
            temp.path().join("1.mp4"),
            include_bytes!("../tests/fixtures/tones.mp4"),
        )
        .unwrap();
        let id = db.upsert_scanned_file("1.mp4", 8, 0).unwrap();
        let ui = Weak::<AppWindow>::default();
        let mut playback = Playback {
            volume: Some(0),
            ..Default::default()
        };
        playback
            .open(&db, Some(&root), None, &ui, id, None)
            .unwrap();
        let wait_for = |p: &mut Playback, state| {
            let start = Instant::now();
            loop {
                assert!(start.elapsed() < Duration::from_secs(8));
                assert!(matches!(p.tick(&db, &ui).unwrap(), Advance::Stay));
                if p.current.as_ref().unwrap().received_frame
                    && p.current.as_ref().unwrap().pending_pause.is_none()
                    && p.engine.as_ref().unwrap().state() == state
                {
                    break;
                }
                thread::sleep(Duration::from_millis(12));
            }
        };
        wait_for(&mut playback, State::Playing);
        playback.command(&db, PlayerAction::BeginScrub, 0.).unwrap();
        wait_for(&mut playback, State::Paused);
        let before = db.position(id).unwrap();
        playback
            .command(&db, PlayerAction::CancelScrub, 0.)
            .unwrap();
        assert_eq!(db.position(id).unwrap(), before);
        wait_for(&mut playback, State::Playing);
        playback.command(&db, PlayerAction::Toggle, 0.).unwrap();
        assert_eq!(playback.state_wait(), Some(Duration::from_millis(4)));
        wait_for(&mut playback, State::Paused);
        assert_ne!(playback.state_wait(), Some(Duration::from_millis(4)));
        let before = db.position(id).unwrap();
        playback.command(&db, PlayerAction::BeginScrub, 0.).unwrap();
        playback
            .command(&db, PlayerAction::CancelScrub, 0.)
            .unwrap();
        assert_eq!(db.position(id).unwrap(), before);
        assert_eq!(playback.engine.as_ref().unwrap().state(), State::Paused);
        playback.command(&db, PlayerAction::BeginScrub, 0.).unwrap();
        playback.command(&db, PlayerAction::PlayAt, 0.5).unwrap();
        wait_for(&mut playback, State::Playing);
        assert!(
            db.position(id)
                .unwrap()
                .is_some_and(|ms| (3800..=4200).contains(&ms))
        );
        playback.close(&db, None, &ui).unwrap();
    }

    #[test]
    fn end_holds_last_picture_replays_and_clears_history() {
        let temp = common::Temp::new();
        let dir = temp.path().join("Видео");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("1.mp4"),
            include_bytes!("../tests/fixtures/tones.mp4"),
        )
        .unwrap();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let root = volume::save_root(&dir).unwrap();
        let id = db.upsert_scanned_file("1.mp4", 8, 0).unwrap();
        let next = db.upsert_scanned_file("2.mp4", 8, 0).unwrap();
        db.save_position(id, 6250).unwrap();
        let ui = Weak::<AppWindow>::default();
        let mut playback = Playback {
            volume: Some(0),
            ..Default::default()
        };
        playback
            .open(&db, Some(&root), None, &ui, id, None)
            .unwrap();
        let start = Instant::now();
        while playback.ticking() {
            assert!(start.elapsed() < Duration::from_secs(12));
            assert!(matches!(playback.tick(&db, &ui).unwrap(), Advance::Stay));
            thread::sleep(Duration::from_millis(12));
        }
        let item = playback.current.as_ref().unwrap();
        assert!(playback.visible() && item.ended && item.received_frame);
        assert_eq!(db.position(id).unwrap(), None);
        assert!(
            matches!(playback.command(&db,PlayerAction::Toggle,0.).unwrap(),Advance::Play(video,Some(0)) if video==id)
        );
        assert!(
            matches!(playback.command(&db,PlayerAction::Seek,0.5).unwrap(),Advance::Play(video,Some(pos)) if video==id && (3800..=4200).contains(&pos))
        );
        assert!(matches!(
            playback.command(&db, PlayerAction::Previous, 0.).unwrap(),
            Advance::Stay
        ));
        assert!(
            matches!(playback.command(&db,PlayerAction::Next,0.).unwrap(),Advance::Play(video,None) if video==next)
        );
        playback.close(&db, None, &ui).unwrap();
        assert_eq!(db.position(id).unwrap(), None);
    }

    #[test]
    fn replay_reopens_the_same_file_and_explicit_autoplay_can_advance() {
        let temp = common::Temp::new();
        let db = Db::open(&temp.path().join("test.db")).unwrap();
        let dir = temp.path().join("Кино");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("1.mp4"),
            include_bytes!("../tests/fixtures/tones.mp4"),
        )
        .unwrap();
        let root = volume::save_root(&dir).unwrap();
        let id = db.upsert_scanned_file("1.mp4", 8, 0).unwrap();
        let next = db.upsert_scanned_file("2.mp4", 8, 0).unwrap();
        let ui = Weak::<AppWindow>::default();
        let mut playback = Playback {
            volume: Some(0),
            ..Default::default()
        };
        playback
            .open(&db, Some(&root), None, &ui, id, Some(6300))
            .unwrap();
        let start = Instant::now();
        while playback.ticking() {
            assert!(start.elapsed() < Duration::from_secs(12));
            assert!(matches!(playback.tick(&db, &ui).unwrap(), Advance::Stay));
            thread::sleep(Duration::from_millis(12));
        }
        let old_serial = playback.serial;
        let Advance::Play(video, position) =
            playback.command(&db, PlayerAction::Toggle, 0.).unwrap()
        else {
            panic!("No replay")
        };
        playback
            .open(&db, Some(&root), None, &ui, video, position)
            .unwrap();
        assert!(playback.catalog_anchor(old_serial).is_none());
        assert!(matches!(
            playback.choose_following(&db, old_serial, next).unwrap(),
            Advance::Stay
        ));
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(12));
            assert!(matches!(playback.tick(&db, &ui).unwrap(), Advance::Stay));
            let item = playback.current.as_ref().unwrap();
            if item.received_frame && item.position > 0 {
                assert!(item.id == id && !item.ended && item.position < 4000);
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }
        playback.command(&db, PlayerAction::Autoplay, 1.).unwrap();
        playback.command(&db, PlayerAction::Seek, 0.82).unwrap();
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(12));
            match playback.tick(&db, &ui).unwrap() {
                Advance::Play(other, None) if other == next => break,
                Advance::Stay => thread::sleep(Duration::from_millis(12)),
                _ => panic!("Incorrect autoplay target"),
            }
        }
        assert_eq!(db.position(id).unwrap(), None);
        playback.close(&db, None, &ui).unwrap();
    }
}
