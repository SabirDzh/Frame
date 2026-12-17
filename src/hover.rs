//! A single short, silent preview. It lives on the library thread, never
//! publishes playback progress and never runs alongside another decoder.
use super::AppWindow;
use local_video_library::{
    db::{Db, SavedLibraryRoot},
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

pub struct Hover {
    id: i64,
    engine: VlcPlayer,
    started: Instant,
    last: Option<Instant>,
    queued: Arc<AtomicBool>,
}

impl Hover {
    pub fn open(
        db: &Db,
        root: &SavedLibraryRoot,
        id: i64,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let VolumeStatus::Available(path) = volume::resolve_root_path(root) else {
            return Err(io::Error::other("Disconnected").into());
        };
        let row = db
            .video_card(id)?
            .ok_or_else(|| io::Error::other("Missing video"))?;
        let source = player::resolve_video(&path, &row.rel_path)?;
        let mut engine = VlcPlayer::new_preview()?;
        engine.open_file(&source, 0)?;
        Ok(Self {
            id,
            engine,
            started: Instant::now(),
            last: None,
            queued: Arc::default(),
        })
    }

    pub fn tick(&mut self, ui: &Weak<AppWindow>) -> bool {
        if self.started.elapsed() >= Duration::from_secs(8)
            || matches!(self.engine.state(), State::Failed | State::Ended)
        {
            return false;
        }
        if !self.queued.load(Ordering::Acquire)
            && self
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(60))
            && let Some(frame) = self.engine.take_frame()
        {
            self.last = Some(Instant::now());
            let queued = self.queued.clone();
            queued.store(true, Ordering::Release);
            let id = self.id.to_string();
            let duration = self.engine.duration_ms().clamp(1, 8000);
            let progress = (self.engine.position_ms() as f32 / duration as f32).clamp(0., 1.);
            let _ = ui.upgrade_in_event_loop(move |w| {
                w.set_hover_progress(progress);
                w.set_hover_image(Image::from_rgba8(frame));
                w.set_hover_id(id.into());
                queued.store(false, Ordering::Release);
            });
        }
        true
    }
}
