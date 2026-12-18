//! One silent, full-length inline player on the library thread. No sound,
//! external subtitle lookup, thumbnail generation or second simultaneous decoder.
use super::AppWindow;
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
    opened: Instant,
    last: Option<Instant>,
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
        let mut engine = VlcPlayer::new_preview()?;
        engine.open_file(&source, position)?;
        Ok(Self {
            id,
            engine,
            length: 0,
            position,
            history: history.then(Watch::default),
            resumed: history && position > 0,
            seek_started: (position > 0).then(Instant::now),
            opened: Instant::now(),
            last: None,
            queued: Arc::default(),
        })
    }

    pub fn seek(&mut self, id: i64, fraction: f32) {
        if self.id != id || !fraction.is_finite() || self.length <= 0 || self.last.is_none() {
            return;
        }
        let target = (fraction.clamp(0., 1.) as f64 * self.length as f64).round() as i64;
        self.position = target.min(self.length - 1);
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
        // VLC may still report the old timestamp immediately after a seek.
        if time < 0
            || self.seek_started.is_some_and(|t| {
                now.duration_since(t) < Duration::from_secs(1) && self.position.abs_diff(time) > 750
            })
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
            self.last = Some(now);
            let queued = self.queued.clone();
            queued.store(true, Ordering::Release);
            let id = self.id.to_string();
            let elapsed = self.position as f32 / 1000.;
            let duration = self.length as f32 / 1000.;
            if ui
                .upgrade_in_event_loop(move |w| {
                    w.set_hover_duration(duration);
                    w.set_hover_elapsed(elapsed);
                    w.set_hover_image(Image::from_rgba8(frame));
                    w.set_hover_id(id.into());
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

    #[test]
    fn hover_full_length_seek_history_resume_and_disable() {
        let dir = crate::common::Temp::new();
        let name = "Проверка 01.mp4";
        let file = dir.path().join(name);
        let tools = std::env::var_os("LVL_TEST_TOOLS")
            .map(|dir| MediaTools::from_directory(Path::new(&dir)))
            .unwrap_or_else(|| MediaTools::installed().unwrap());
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
        assert!(h.length.abs_diff(16_000) < 150);
        h.seek(id + 1, 0.75);
        h.seek(id, f32::NAN);
        assert!(h.seek_started.is_none());
        h.seek(id, 0.75);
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
        h.seek(id, 0.25);
        assert_eq!(h.finish(&db).unwrap(), Some(id));
        drop(db);
        let db = Db::open(&path).unwrap();
        let saved = db.position(id).unwrap().unwrap();
        assert!(saved.abs_diff(4000) < 180, "saved = {saved}");

        let mut h = Hover::open(&db, &root, id, false).unwrap();
        wait(&db, &mut h, |h| h.position > 9_750);
        assert!(h.handoff(id).unwrap() > 9_500);
        h.seek(id, 0.95);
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
        h.seek(id, 0.96);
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
