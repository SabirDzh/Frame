//! One full-length inline player on the library thread. Each card starts
//! with both tracks off. Never search for external media or start a second player.
use super::{AppWindow, PreviewControl, PreviewTracks};
use local_video_library::{
    db::{Db, DbError, SavedLibraryRoot},
    player::{self, State, VlcPlayer},
    volume::{self, VolumeStatus},
};
use slint::{Image, Weak};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const HISTORY_AFTER: Duration = Duration::from_secs(5);
const SAVE_EVERY: Duration = Duration::from_secs(3);

// A queued clock reading can still be from before a short seek. Allow for frame
// rounding and time actually played, then trust the clock again if seeking failed.
fn seek_time_matches(target_ms: i64, time_ms: i64, elapsed: Duration) -> bool {
    const FRAME_MARGIN_MS: i64 = 40;
    elapsed >= Duration::from_secs(1)
        || (-FRAME_MARGIN_MS..=elapsed.as_millis() as i64 + FRAME_MARGIN_MS)
            .contains(&(time_ms - target_ms))
}

/// Count only visible playback. Opening the file, waiting for frames, and
/// seeking across a long interval must not qualify a casual hover for history.
#[derive(Default)]
struct Watch {
    played: Duration,
    advancing_since: Option<Instant>,
    saved_at: Option<Duration>,
}

impl Watch {
    fn observe(&mut self, now: Instant, playing: bool) {
        if playing {
            if let Some(previous) = self.advancing_since.replace(now) {
                self.played += now.duration_since(previous).min(Duration::from_millis(500));
            }
        } else {
            self.advancing_since = None;
        }
    }

    fn due(&self, leaving: bool) -> bool {
        self.played >= HISTORY_AFTER
            && (leaving || self.saved_at.is_none_or(|t| self.played - t >= SAVE_EVERY))
    }
}

pub struct Hover {
    id: i64,
    engine: VlcPlayer,
    length: i64,
    position: i64,
    history: Option<Watch>,
    resumed: bool,
    seek_started: Option<Instant>,
    seek_serial: i32,
    opened: Instant,
    last: Option<Instant>,
    tracks: PreviewTracks,
    checked_tracks: Option<Instant>,
    queued: Arc<AtomicBool>,
}

impl Hover {
    pub fn open(
        db: &Db,
        root: &SavedLibraryRoot,
        id: i64,
        history: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let VolumeStatus::Available(path) = volume::resolve_root_path(root) else {
            return Err(io::Error::other("Disconnected").into());
        };
        let row = db
            .video_card(id)?
            .ok_or_else(|| io::Error::other("Missing video"))?;
        let source = player::resolve_video(&path, &row.rel_path)?;
        let position = row
            .position_ms
            .filter(|&p| p > 0 && row.duration_ms.is_none_or(|d| d <= 0 || p < d))
            .unwrap_or(0);
        let mut engine = VlcPlayer::new_card_preview()?;
        let media = player::PreparedMedia::local(&source)?.with_catalog_duration(row.duration_ms);
        engine.open_prepared(media, position)?;
        Ok(Self {
            id,
            engine,
            length: 0,
            position,
            history: history.then(Watch::default),
            resumed: history && position > 0,
            seek_started: (position > 0).then(Instant::now),
            seek_serial: 0,
            opened: Instant::now(),
            last: None,
            tracks: PreviewTracks::default(),
            checked_tracks: None,
            queued: Arc::default(),
        })
    }

    fn refresh_tracks(&mut self, now: Instant) {
        // Streams in a transport stream may arrive after the first frame.
        // Avoid allocating track descriptions on every video frame.
        if self
            .checked_tracks
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2))
        {
            self.tracks.has_audio = !self.engine.audio_tracks().is_empty();
            self.tracks.has_subtitles = self.engine.subtitle_tracks().iter().any(|t| t.id >= 0);
            self.checked_tracks = Some(now);
        }
        self.tracks.audio = self.engine.audio_track() >= 0;
        self.tracks.subtitles = self.engine.subtitle_track() >= 0;
        self.tracks.caption = self.engine.caption(self.position).into();
    }

    pub fn toggle(&mut self, id: i64, control: PreviewControl) {
        if self.id != id || self.last.is_none() || self.engine.is_ended() {
            return;
        }
        match control {
            PreviewControl::Audio => {
                if self.engine.audio_track() >= 0 {
                    self.engine.set_audio_track(-1);
                } else if let Some(track) = self.engine.audio_tracks().first() {
                    self.engine.set_audio_track(track.id);
                }
            }
            PreviewControl::Subtitles => {
                if self.engine.subtitle_track() >= 0 {
                    self.engine.set_subtitle_track(-1);
                } else if let Some(track) = self.engine.subtitle_tracks().iter().find(|t| t.id >= 0)
                {
                    self.engine.set_subtitle_track(track.id);
                }
            }
        }
        self.checked_tracks = None;
    }

    pub fn seek(&mut self, id: i64, fraction: f32, serial: i32) {
        if self.id != id || !fraction.is_finite() || self.length <= 0 || self.last.is_none() {
            return;
        }
        let target = (fraction.clamp(0., 1.) as f64 * self.length as f64).round() as i64;
        self.position = target.min(self.length - 1);
        self.seek_serial = serial;
        self.engine.seek_ms(self.position);
        self.seek_started = Some(Instant::now());
        if let Some(watch) = &mut self.history {
            watch.advancing_since = None;
        }
    }

    pub fn handoff(&self, id: i64) -> Option<i64> {
        (self.id == id && self.last.is_some() && !self.engine.is_ended()).then_some(self.position)
    }

    fn observe_position(&mut self, now: Instant) {
        let time = self.engine.position_ms();
        if time < 0
            || self
                .seek_started
                .is_some_and(|t| !seek_time_matches(self.position, time, now.duration_since(t)))
        {
            return;
        }
        self.seek_started = None;
        self.position = time;
    }

    fn checkpoint(&mut self, db: &Db, leaving: bool) -> Result<(), DbError> {
        if let Some(watch) = self.history.as_mut().filter(|w| w.due(leaving)) {
            if self.engine.is_ended() || self.position == 0 {
                db.clear_position(self.id)?;
            } else {
                db.save_position(self.id, self.position)?;
            }
            watch.saved_at = Some(watch.played);
        }
        Ok(())
    }

    /// Finalize before opening another database, handing off to the player
    /// or resuming indexing. Return the affected row only for real changes.
    pub fn finish(mut self, db: &Db) -> Result<Option<i64>, DbError> {
        if self.engine.state() == State::Playing {
            self.observe_position(Instant::now());
        }
        // A resumed video can have less than five seconds left. Once it
        // really ends, don't leave the user stuck replaying that last bit.
        if self.resumed && self.last.is_some() && self.engine.is_ended() {
            db.clear_position(self.id)?;
            return Ok(Some(self.id));
        }
        self.checkpoint(db, true)?;
        Ok(self.history.and_then(|w| w.saved_at.map(|_| self.id)))
    }

    pub fn tick(&mut self, db: &Db, ui: &Weak<AppWindow>) -> Result<bool, DbError> {
        let state = self.engine.state();
        if matches!(state, State::Failed | State::Ended) {
            return Ok(false);
        }
        let now = Instant::now();
        if now.duration_since(self.last.unwrap_or(self.opened)) > Duration::from_secs(15) {
            return Ok(false);
        }
        let duration = self.engine.duration_ms();
        if duration > 0 {
            self.length = duration;
        }
        self.observe_position(now);
        if let Some(watch) = &mut self.history {
            let recent_frame = self
                .last
                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1));
            watch.observe(
                now,
                state == State::Playing && recent_frame && self.seek_started.is_none(),
            );
        }
        self.checkpoint(db, false)?;
        if !self.queued.load(Ordering::Acquire)
            && self
                .last
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(60))
            && let Some(frame) = self.engine.take_frame()
        {
            let first = self.last.is_none();
            self.last = Some(now);
            self.refresh_tracks(now);
            let tracks = self.tracks.clone();
            let queued = self.queued.clone();
            queued.store(true, Ordering::Release);
            let id = self.id;
            let key = id.to_string();
            let elapsed = self.position as f32 / 1000.;
            let seek_ack = self.seek_started.is_none().then_some(self.seek_serial);
            let duration = self.length as f32 / 1000.;
            if ui
                .upgrade_in_event_loop(move |w| {
                    if first {
                        crate::Cards::with(&w, |cards| cards.first_frame(id, &frame));
                    }
                    w.set_hover_tracks(tracks);
                    w.set_hover_duration(duration);
                    w.set_hover_elapsed(elapsed);
                    if let Some(serial) = seek_ack {
                        w.set_hover_seek_ack(serial);
                    }
                    w.set_hover_image(Image::from_rgba8(frame));
                    w.set_hover_id(key.into());
                    queued.store(false, Ordering::Release);
                })
                .is_err()
            {
                self.queued.store(false, Ordering::Release);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use local_video_library::{db::FeedQuery, scanner::media_tools::MediaTools};
    use std::{fs, path::Path, process::Command, thread};

    #[test]
    fn hover_short_seeks_reject_stale_clock_in_both_directions() {
        let elapsed = Duration::from_millis(60);
        assert!(!seek_time_matches(3000, 2650, elapsed));
        assert!(!seek_time_matches(3000, 3350, elapsed));
        assert!(seek_time_matches(3000, 2980, elapsed));
        assert!(seek_time_matches(3000, 3060, elapsed));
        assert!(seek_time_matches(3000, 3350, Duration::from_millis(350)));
        assert!(seek_time_matches(3000, 8000, Duration::from_secs(1)));
    }

    #[test]
    fn hover_history_counts_playback_and_throttles_writes() {
        let mut watch = Watch::default();
        let mut now = Instant::now();
        watch.observe(now, true);
        for _ in 0..49 {
            now += Duration::from_millis(100);
            watch.observe(now, true);
        }
        assert!(!watch.due(true));
        watch.observe(now, false);
        now += Duration::from_secs(60);
        watch.observe(now, true);
        assert!(!watch.due(false));
        now += Duration::from_millis(100);
        watch.observe(now, true);
        assert!(watch.due(false));
        watch.saved_at = Some(watch.played);
        assert!(!watch.due(false));
        assert!(watch.due(true));
        for _ in 0..6 {
            now += Duration::from_millis(500);
            watch.observe(now, true);
        }
        assert!(watch.due(false));
    }

    fn tools() -> MediaTools {
        std::env::var_os("LVL_TEST_TOOLS")
            .map(|dir| MediaTools::from_directory(Path::new(&dir)))
            .unwrap_or_else(|| MediaTools::installed().unwrap())
    }

    #[test]
    fn hover_tracks_start_off_toggle_only_on_current_card_and_reset() {
        let dir = crate::common::Temp::new();
        let name = "Видео.mkv";
        let file = dir.path().join(name);
        let tones = dir.path().join("tones.mp4");
        let words = dir.path().join("words.mkv");
        fs::write(&tones, include_bytes!("../tests/fixtures/tones.mp4")).unwrap();
        fs::write(&words, include_bytes!("../tests/fixtures/words.mkv")).unwrap();
        // A black image makes the actual subtitle pixels observable. Mark
        // the first subtitle as default to exercise VLC's opt-in policy.
        assert!(
            Command::new(tools().ffmpeg)
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    "file",
                    "-threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=black:size=640x360:rate=15:duration=12",
                    "-protocol_whitelist",
                    "file",
                    "-threads",
                    "1",
                    "-i"
                ])
                .args([&tones])
                .args(["-protocol_whitelist", "file", "-threads", "1", "-i"])
                .args([&words])
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-map",
                    "2:s",
                    "-c:v",
                    "mpeg4",
                    "-threads",
                    "1",
                    "-c:a",
                    "copy",
                    "-c:s",
                    "copy",
                    "-disposition:s:0",
                    "default",
                    "-n"
                ])
                .args([&file])
                .status()
                .unwrap()
                .success()
        );
        let root = volume::save_root(dir.path()).unwrap();
        let db = Db::open(&dir.path().join("library.db")).unwrap();
        let id = db
            .upsert_scanned_file(name, fs::metadata(&file).unwrap().len() as i64, 0)
            .unwrap();
        let open = || {
            let mut h = Hover::open(&db, &root, id, false).unwrap();
            let start = Instant::now();
            while h.last.is_none() || h.position < 350 {
                assert!(h.tick(&db, &Weak::default()).unwrap());
                assert!(start.elapsed() < Duration::from_secs(12));
                thread::sleep(Duration::from_millis(25));
            }
            assert!(h.tracks.has_audio && h.tracks.has_subtitles);
            assert!(!h.tracks.audio && !h.tracks.subtitles);
            h
        };
        let mut h = open();
        let frame_has_text = |h: &Hover| {
            let start = Instant::now();
            loop {
                if let Some(frame) = h.engine.take_frame() {
                    return frame.as_slice().iter().any(|pixel| pixel.r > 150);
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(15));
            }
        };
        h.toggle(id + 1, PreviewControl::Subtitles);
        h.toggle(id + 1, PreviewControl::Audio);
        assert!(!frame_has_text(&h));
        h.refresh_tracks(Instant::now());
        assert!(!h.tracks.audio && !h.tracks.subtitles);
        h.toggle(id, PreviewControl::Subtitles);
        // Seek ahead to the next subtitle cue, bypassing any already
        // demuxed packets from before the track was enabled.
        h.engine.seek_ms(8700);
        let start = Instant::now();
        while !frame_has_text(&h) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "missing subtitle pixels"
            );
        }
        h.refresh_tracks(Instant::now());
        assert!(!h.tracks.audio && h.tracks.subtitles);
        h.toggle(id, PreviewControl::Subtitles);
        thread::sleep(Duration::from_millis(300));
        h.refresh_tracks(Instant::now());
        assert!(!h.tracks.subtitles && !frame_has_text(&h));
        h.toggle(id, PreviewControl::Subtitles);
        drop(h);
        drop(open());
        assert_eq!(db.position(id).unwrap(), None);
    }

    #[test]
    fn hover_full_length_seek_history_resume_and_disable() {
        let dir = crate::common::Temp::new();
        let name = "Проверка 01.mp4";
        let file = dir.path().join(name);
        let tools = tools();
        assert!(
            Command::new(tools.ffmpeg)
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    "file",
                    "-threads",
                    "1",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=480x270:rate=10:duration=16",
                    "-c:v",
                    "mpeg4",
                    "-threads",
                    "1",
                    "-n",
                ])
                .args([&file])
                .status()
                .unwrap()
                .success()
        );
        let bytes = fs::read(&file).unwrap();
        let path = dir.path().join("library.db");
        let root = volume::save_root(dir.path()).unwrap();
        let db = Db::open(&path).unwrap();
        let id = db.upsert_scanned_file(name, bytes.len() as i64, 0).unwrap();
        let job = db.next_pending_job().unwrap().unwrap();
        db.finish_job(&job, 16_000, "1.jpg").unwrap();
        let recent = FeedQuery {
            continuing: true,
            ..Default::default()
        };
        let wait = |db: &Db, h: &mut Hover, ready: fn(&Hover) -> bool| {
            let start = Instant::now();
            while !ready(h) {
                assert!(
                    start.elapsed() < Duration::from_secs(22),
                    "time = {}",
                    h.position
                );
                assert!(
                    h.tick(db, &Weak::default()).unwrap(),
                    "stopped at {}",
                    h.position
                );
                thread::sleep(Duration::from_millis(35));
            }
        };
        let mut h = Hover::open(&db, &root, id, true).unwrap();
        wait(&db, &mut h, |h| h.last.is_some() && h.length > 0);
        assert!(!h.tracks.has_audio && !h.tracks.has_subtitles);
        assert!(h.length.abs_diff(16_000) < 150);
        h.seek(id + 1, 0.75, 1);
        h.seek(id, f32::NAN, 2);
        assert!(h.seek_started.is_none());
        assert_eq!(h.seek_serial, 0);
        h.seek(id, 0.75, 3);
        assert_eq!(h.seek_serial, 3);
        assert!(h.handoff(id).unwrap().abs_diff(12_000) < 150);
        assert_eq!(h.handoff(id + 1), None);
        wait(&db, &mut h, |h| {
            h.seek_started.is_none() && h.position > 11_500
        });
        assert_eq!(h.finish(&db).unwrap(), None);
        assert_eq!(db.count_feed(&recent).unwrap(), 0);

        let mut h = Hover::open(&db, &root, id, true).unwrap();
        wait(&db, &mut h, |h| h.position > 8_350);
        assert_eq!(db.count_feed(&recent).unwrap(), 1);
        assert!(db.position(id).unwrap().unwrap() >= 4_000);
        h.seek(id, 0.25, 4);
        assert_eq!(h.finish(&db).unwrap(), Some(id));
        drop(db);
        let db = Db::open(&path).unwrap();
        let saved = db.position(id).unwrap().unwrap();
        assert!(saved.abs_diff(4000) < 180, "saved = {saved}");

        let mut h = Hover::open(&db, &root, id, false).unwrap();
        wait(&db, &mut h, |h| h.position > 9_750);
        assert!(h.handoff(id).unwrap() > 9_500);
        h.seek(id, 0.95, 5);
        assert!(h.handoff(id).unwrap() > 12_000);
        wait_for_end(&db, &mut h);
        assert_eq!(h.finish(&db).unwrap(), None);
        assert_eq!(db.position(id).unwrap(), Some(saved));

        let mut h = Hover::open(&db, &root, id, true).unwrap();
        assert_eq!(h.position, saved);
        wait(&db, &mut h, |h| {
            h.last.is_some() && h.seek_started.is_none()
        });
        assert!(h.position.abs_diff(saved) < 1000);
        h.seek(id, 0.96, 6);
        wait_for_end(&db, &mut h);
        h.finish(&db).unwrap();
        assert_eq!(db.count_feed(&recent).unwrap(), 0);
        assert_eq!(fs::read(file).unwrap(), bytes);
    }

    fn wait_for_end(db: &Db, h: &mut Hover) {
        let end = Instant::now();
        while h.tick(db, &Weak::default()).unwrap() {
            assert!(end.elapsed() < Duration::from_secs(6));
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(h.engine.state(), State::Ended);
    }
}
