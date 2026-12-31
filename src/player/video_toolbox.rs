//! Local hardware video path for macOS. The decoder owns the compressed
//! stream. Only the presentation clock and user commands cross threads.
use super::{
    Frame, Output, PreparedMedia, State, Track,
    av_tracks::{Mix, Streams},
    frames::{self, Mailbox},
};
use std::{
    ffi::{c_char, c_void},
    ptr::{self, NonNull},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Handle = *mut c_void;
unsafe extern "C" {
    fn frame_vt_prepare();
    fn frame_vt_open(
        uri: *const c_char,
        w: *mut u32,
        h: *mut u32,
        duration: *mut f64,
        fps: *mut f64,
    ) -> Handle;
    fn frame_vt_cover(
        uri: *const c_char,
        bytes: *mut u8,
        capacity: usize,
        written: *mut usize,
    ) -> bool;
    fn frame_vt_close(reader: Handle);
    fn frame_vt_seek(reader: Handle, seconds: f64) -> bool;
    fn frame_vt_read(reader: Handle, earliest: f64, pts: *mut f64, pixel: *mut Handle) -> i32;
    fn frame_vt_render(reader: Handle, pixel: Handle, rgba: *mut u8, w: u32, h: u32, sharpen: bool);
    fn CVPixelBufferRelease(pixel: Handle);
}

pub(super) fn prepare() {
    // SAFETY: initializes only framework state, with no caller-owned memory.
    unsafe { frame_vt_prepare() }
}

pub(crate) fn cover(path: &std::path::Path) -> Option<Vec<u8>> {
    let (uri, demux) = super::input(path).ok()?;
    if demux != c":demux=mp4" {
        return None;
    }
    let mut bytes = vec![0; 512 * 1024];
    let mut len = 0usize;
    // SAFETY: URI and the bounded destination live through the synchronous call.
    if !unsafe { frame_vt_cover(uri.as_ptr(), bytes.as_mut_ptr(), bytes.len(), &mut len) } {
        return None;
    }
    bytes.truncate(len);
    Some(bytes)
}

struct Reader(NonNull<c_void>);
// SAFETY: sole ownership moves from open to one worker. Neither AVAssetReader
// nor the VT session is used concurrently, and no UI object crosses threads.
unsafe impl Send for Reader {}
impl Drop for Reader {
    fn drop(&mut self) {
        unsafe { frame_vt_close(self.0.as_ptr()) }
    }
}

struct Picture {
    pts: f64,
    pixel: NonNull<c_void>,
}
impl Drop for Picture {
    fn drop(&mut self) {
        // Each non-null output of frame_vt_read owns one retain.
        unsafe { CVPixelBufferRelease(self.pixel.as_ptr()) }
    }
}

struct Clock {
    streams: Option<Streams>,
    priming: bool,
    position: f64,
    since: Option<Instant>,
    rate: f32,
    state: State,
    seek: Option<f64>,
    redraw: bool,
    step: bool,
    stop: bool,
}

impl Clock {
    fn time(&self) -> f64 {
        let Some(since) = self.since else {
            return self.position;
        };
        self.streams
            .as_ref()
            .and_then(Streams::time)
            .unwrap_or_else(|| self.position + since.elapsed().as_secs_f64() * self.rate as f64)
    }

    fn set(&mut self, state: State) {
        self.position = self.time();
        let running = state == State::Playing && self.seek.is_none() && !self.priming;
        if let Some(streams) = &self.streams {
            if running {
                if !streams.start(self.position, self.rate) {
                    self.since = None;
                    self.state = State::Failed;
                    return;
                }
            } else if self.since.is_some() {
                streams.pause();
            }
        }
        self.since = running.then(Instant::now);
        self.state = state;
    }

    fn change(&mut self, f: impl FnOnce(&mut Self)) {
        let state = self.state;
        if self.since.is_some() {
            self.set(State::Paused);
        }
        f(self);
        if state == State::Playing {
            self.set(state);
        }
    }
}

struct Control {
    clock: Mutex<Clock>,
    changed: Condvar,
}
impl Control {
    fn clock(&self) -> std::sync::MutexGuard<'_, Clock> {
        self.clock.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn update(&self, change: impl FnOnce(&mut Clock)) {
        change(&mut self.clock());
        self.changed.notify_one();
    }
}

pub(super) struct Hardware {
    control: Arc<Control>,
    worker: Option<JoinHandle<()>>,
    duration: f64,
    pub(super) fps: f32,
}

impl Hardware {
    pub(super) fn open(
        source: &PreparedMedia,
        output: Output,
        start: i64,
        mailbox: &Mailbox,
        mix: Mix,
    ) -> Option<Self> {
        let (mut width, mut height, mut duration, mut fps) = (0, 0, 0., 0.);
        // SAFETY: open copies the URL and writes only the four scalars.
        let reader = Reader(NonNull::new(unsafe {
            frame_vt_open(
                source.uri.as_ptr(),
                &mut width,
                &mut height,
                &mut duration,
                &mut fps,
            )
        })?);
        if !frames::valid_size(width, height)
            || !duration.is_finite()
            || duration <= 0.
            || !(1.0..=1000.0).contains(&fps)
        {
            return None;
        }
        let streams = if output == Output::Sampler {
            None
        } else {
            Some(Streams::open(reader.0.as_ptr(), &source.path, output, mix)?)
        };
        let position = (start.max(0) as f64 / 1000.).min((duration - 1. / fps).max(0.));
        if !unsafe { frame_vt_seek(reader.0.as_ptr(), position) } {
            return None;
        }
        let control = Arc::new(Control {
            clock: Mutex::new(Clock {
                streams,
                priming: true,
                position,
                since: None,
                state: State::Opening,
                rate: 1.,
                seek: None,
                redraw: false,
                step: false,
                stop: false,
            }),
            changed: Condvar::new(),
        });
        let shared = control.clone();
        let video = Video {
            reader,
            mailbox: mailbox.clone(),
            width,
            height,
            duration,
            fps,
            preview: output != Output::Player,
        };
        let worker = thread::Builder::new()
            .name("video-toolbox".into())
            .spawn(move || {
                if video.play(&shared, position).is_err() {
                    shared.update(|c| c.set(State::Failed));
                }
            })
            .ok()?;
        Some(Self {
            control,
            worker: Some(worker),
            duration,
            fps: fps as f32,
        })
    }

    pub(super) fn state(&self) -> State {
        self.control.clock().state
    }
    pub(super) fn position_ms(&self) -> i64 {
        (self.control.clock().time().min(self.duration) * 1000.).round() as i64
    }
    pub(super) fn duration_ms(&self) -> i64 {
        (self.duration * 1000.).round() as i64
    }
    pub(super) fn rate(&self) -> f32 {
        self.control.clock().rate
    }
    pub(super) fn set_rate(&self, rate: f32) {
        self.control.update(|c| {
            if c.rate == rate {
                return;
            }
            if c.since.is_some() {
                c.position = c.time();
                c.since = Some(Instant::now());
                if let Some(streams) = &c.streams {
                    streams.set_rate(rate);
                }
            }
            c.rate = rate;
        });
    }
    pub(super) fn pause(&self, pause: bool) {
        self.control.update(|c| {
            if !matches!(c.state, State::Failed | State::Ended) {
                c.step = false;
                c.set(if pause { State::Paused } else { State::Playing });
            }
        });
    }
    pub(super) fn tracks(&self, sound: bool) -> Vec<Track> {
        let c = self.control.clock();
        let Some(s) = &c.streams else {
            return Vec::new();
        };
        if sound {
            s.audio.clone()
        } else {
            s.subtitles.clone()
        }
    }

    pub(super) fn track(&self, sound: bool) -> i32 {
        self.control
            .clock()
            .streams
            .as_ref()
            .map_or(-1, |s| if sound { s.sound } else { s.text })
    }

    pub(super) fn select(&self, sound: bool, id: i32) -> bool {
        let mut c = self.control.clock();
        let Some(s) = &mut c.streams else {
            return id == -1;
        };
        let count = if sound {
            s.audio.len()
        } else {
            s.subtitles.len()
        };
        if id < -1 || id >= count as i32 {
            return false;
        }
        if !sound {
            s.text = id;
            return true;
        }
        if s.sound != id {
            c.change(|c| {
                if let Some(s) = &mut c.streams {
                    s.sound = id;
                }
            });
            self.control.changed.notify_one();
        }
        c.state != State::Failed
    }

    pub(super) fn attach_voice(&self, uri: Option<&std::ffi::CStr>, level: i32) -> bool {
        let mut attached = false;
        self.control.update(|c| {
            if c.streams.as_ref().is_some_and(|s| s.sound >= 0) {
                c.change(|c| {
                    if let Some(s) = &c.streams {
                        attached = s.attach_voice(uri, level);
                    }
                });
            }
        });
        attached
    }
    pub(super) fn voice_time(&self) -> Option<i64> {
        self.control.clock().streams.as_ref()?.voice_time()
    }
    pub(super) fn voice_volume(&self, level: i32) {
        if let Some(s) = &self.control.clock().streams {
            s.voice_volume(level);
        }
    }

    pub(super) fn effects(&self, level: bool, voice: bool) -> bool {
        self.control.update(|c| {
            c.change(|c| {
                if let Some(s) = &c.streams {
                    s.effects(level, voice);
                }
            })
        });
        self.state() != State::Failed
    }

    pub(super) fn volume(&self, volume: i32) {
        if let Some(s) = &self.control.clock().streams {
            s.volume(volume);
        }
    }

    pub(super) fn caption(&self, ms: i64) -> String {
        self.control
            .clock()
            .streams
            .as_ref()
            .map(|s| s.caption(ms))
            .unwrap_or_default()
    }

    pub(super) fn resize(&self) {
        self.control.update(|c| c.redraw = true);
    }
    pub(super) fn step(&self) {
        self.control.update(|c| c.step = c.state == State::Paused);
    }
    pub(super) fn seek(&self, ms: i64, mailbox: &Mailbox) {
        let target = (ms.max(0) as f64 / 1000.).min((self.duration - 1. / self.fps as f64).max(0.));
        self.control.update(|c| {
            if c.state == State::Failed {
                return;
            }
            c.set(if c.state == State::Paused {
                State::Paused
            } else {
                State::Opening
            });
            c.priming = true;
            c.seek = Some(target);
            c.step = false;
            c.since = None;
            c.position = target;

            mailbox.take();
        });
    }
}

impl Drop for Hardware {
    fn drop(&mut self) {
        self.control.update(|c| c.stop = true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Video {
    reader: Reader,
    mailbox: Mailbox,
    width: u32,
    height: u32,
    duration: f64,
    fps: f64,
    preview: bool,
}

impl Video {
    fn play(&self, control: &Control, mut target: f64) -> Result<(), ()> {
        let mut buffers = [None::<Frame>, None];
        let mut queue = Vec::<Picture>::new();
        let mut eof = false;
        let mut first = true;
        let mut current: Option<Picture> = None;
        let reader = self.reader.0.as_ptr();
        loop {
            let mut clock = control.clock();
            if clock.stop || clock.state == State::Failed {
                return Ok(());
            }
            if clock.since.is_some() && clock.streams.as_ref().is_some_and(Streams::failed) {
                return Err(());
            }
            if let Some(position) = clock.seek.take() {
                drop(clock);
                queue.clear();
                if !unsafe { frame_vt_seek(reader, position) } {
                    return Err(());
                }
                target = position;
                first = true;
                current = None;
                eof = false;
                continue;
            }
            if !first && clock.redraw && matches!(clock.state, State::Paused | State::Ended) {
                clock.redraw = false;
                drop(clock);
                if let Some(picture) = &current {
                    let frame = self.render(picture, &mut buffers);
                    let clock = control.clock();
                    if !clock.stop && clock.seek.is_none() {
                        self.mailbox.publish(frame);
                    }
                }
                continue;
            }
            if !first && !clock.step && matches!(clock.state, State::Paused | State::Ended) {
                drop(control.changed.wait(clock));
                continue;
            }

            // Compressed samples are in decode order. Keep a bounded window
            // of pixel buffers in PTS order, including B frames after seeks.
            // At the start of the track no B-frame can precede PTS zero.
            // Keep reordering on seeks and for non-zero first timestamps.
            let at_start = first && target == 0. && queue.first().is_some_and(|p| p.pts == 0.);
            if !eof && !at_start && queue.len() < 5 {
                drop(clock);
                let mut pts = 0.;
                let mut pixel = ptr::null_mut();
                let earliest = target - 1. / self.fps.min(60.);
                // SAFETY: synchronous, returns either null or a retained buffer.
                let status = unsafe { frame_vt_read(reader, earliest, &mut pts, &mut pixel) };
                if let Some(pixel) = NonNull::new(pixel) {
                    let picture = Picture { pts, pixel };
                    if pts.is_finite() && current.as_ref().is_none_or(|last| pts > last.pts) {
                        let at = queue.partition_point(|p| p.pts < pts);
                        queue.insert(at, picture);
                    }
                }
                if status < 0 {
                    return Err(());
                }
                eof = status == 0;
                continue;
            }
            if eof && queue.is_empty() && clock.step {
                clock.step = false;
                continue;
            }
            let due = queue.first().map_or(self.duration, |p| p.pts);
            // Core Image conversion and presentation through Slint/Metal
            // cost ~two 60 Hz intervals. Start that work before the audio
            // deadline. Never advance the media clock or end playback early.
            let lead = if !first
                && !self.preview
                && !queue.is_empty()
                && clock.streams.as_ref().is_some_and(|s| s.sound >= 0)
            {
                0.033
            } else {
                0.
            };
            let delay = (due - clock.time()) / clock.rate as f64 - lead;
            if !first && !clock.step && delay > 0. {
                drop(
                    control
                        .changed
                        .wait_timeout(clock, Duration::from_secs_f64(delay.min(1.))),
                );
                continue;
            }
            if queue.is_empty() {
                if first {
                    return Err(());
                }
                clock.set(State::Ended);
                continue;
            }
            let picture = queue.remove(0);
            // A frame must still be current when Metal presents it. At high
            // rates, converting every decoded reference can consume all the
            // lead time and leave video a full presentation interval late.
            // The first picture after a seek is the one covering the
            // requested media time. Never use presentation lead for it.
            if !clock.step
                && queue
                    .first()
                    .is_some_and(|p| p.pts <= clock.time() + lead * f64::from(clock.rate))
            {
                continue;
            }
            clock.redraw = false;
            let stepping = !first && std::mem::take(&mut clock.step);
            drop(clock);
            let frame = self.render(&picture, &mut buffers);
            let mut clock = control.clock();
            if clock.stop || clock.seek.is_some() {
                continue;
            }
            if stepping && clock.state == State::Paused {
                clock.position = picture.pts;
            }
            if first {
                first = false;
                clock.priming = false;
                if clock.state != State::Paused {
                    clock.set(State::Playing);
                }
            }
            current = Some(picture);
            self.mailbox.publish(frame);
        }
    }

    fn render(&self, picture: &Picture, buffers: &mut [Option<Frame>; 2]) -> Frame {
        let (w, h, sharpen) = self
            .mailbox
            .dimensions(self.width, self.height, self.preview);
        let [front, back] = buffers;
        if back
            .as_ref()
            .is_none_or(|b| (b.width(), b.height()) != (w, h))
        {
            *back = Some(Frame::new(w, h));
        }
        let frame = back.as_mut().unwrap();
        // SAFETY: the retained pixel and the unique w*h*4 output slice
        // outlive this synchronous Core Image render.
        unsafe {
            frame_vt_render(
                self.reader.0.as_ptr(),
                picture.pixel.as_ptr(),
                frame.make_mut_bytes().as_mut_ptr(),
                w,
                h,
                sharpen,
            );
        }
        let result = frame.clone();
        std::mem::swap(front, back);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common::Temp, player::VlcPlayer};
    use std::{fs, sync::mpsc};

    #[test]
    fn video_toolbox_clock_preserves_paused_time_and_rate() {
        let mut clock = Clock {
            streams: None,
            priming: false,
            position: 2.5,
            since: None,
            rate: 2.,
            state: State::Paused,
            seek: None,
            redraw: false,
            step: false,
            stop: false,
        };
        clock.set(State::Playing);
        clock.since = Some(Instant::now() - Duration::from_secs(2));
        clock.set(State::Paused);
        assert!(clock.time() >= 6.5);
        assert_eq!(clock.time(), clock.position);
        clock.seek = Some(1.);
        clock.set(State::Playing);
        assert!(clock.since.is_none());
    }

    #[test]
    fn video_toolbox_seek_on_pause_reopen_and_software_fallback() {
        let temp = Temp::new();
        let file = temp.path().join("Цвет 100% #.mp4");
        fs::write(&file, include_bytes!("../../tests/fixtures/colors.mp4")).unwrap();
        let mut player = VlcPlayer::new().unwrap();
        let (tx, rx) = mpsc::channel();
        player.on_frame_ready(move || {
            let _ = tx.send(());
        });
        player.open_file(&file, 0).unwrap();
        let next = |p: &VlcPlayer| {
            let at = Instant::now();
            loop {
                if let Some(frame) = p.take_frame() {
                    return frame;
                }
                assert_ne!(p.state(), State::Failed);
                assert!(at.elapsed() < Duration::from_secs(5));
                let _ = rx.recv_timeout(Duration::from_millis(100));
            }
        };
        let red = next(&player);
        assert!(red.as_slice()[0].r > 200 && red.as_slice()[0].b < 30);
        if player.hardware.is_none() {
            // Hosted macOS CI can lack a hardware decoder. In that case the
            // red picture above must still have arrived through VLC.
            assert!(std::env::var_os("LVL_TEST_REQUIRE_VT").is_none());
            return;
        }
        assert!(player.software.is_none());
        player.set_paused(true);
        assert_eq!(player.state(), State::Paused);
        assert!(player.set_rate(2.));
        assert!(!player.set_rate(f32::NAN));
        assert_eq!(player.rate(), 2.);
        player.set_pip_output(Some((160, 90)));
        for ms in [1400, 100, 1600, 250, 1200] {
            player.seek_ms(ms);
        }
        let blue = next(&player);
        assert_eq!((blue.width(), blue.height()), (160, 90));
        assert!(blue.as_slice()[0].b > 200 && blue.as_slice()[0].r < 30);
        assert_eq!(player.position_ms(), 1200);
        player.set_pip_output(None);
        let restored = next(&player);
        assert_eq!((restored.width(), restored.height()), (320, 180));
        assert!(restored.as_slice()[0].b > 200);
        assert_eq!(player.position_ms(), 1200);
        player.set_quality(5, true);
        let enlarged = next(&player);
        assert_eq!((enlarged.width(), enlarged.height()), (1280, 720));
        assert!(enlarged.as_slice()[0].b > 200);
        assert_eq!(player.position_ms(), 1200);
        player.set_quality(0, false);
        assert_eq!(next(&player).width(), 320);
        player.seek_ms(200);
        let red = next(&player);
        assert_eq!((red.width(), red.height()), (320, 180));
        assert!(red.as_slice()[0].r > 200);
        player.next_frame();
        next(&player);
        assert_eq!(player.position_ms(), 208);
        player.seek_ms(1999);
        assert!(next(&player).as_slice()[0].b > 200);
        player.set_paused(false);
        let start = Instant::now();
        while !player.is_ended() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(10));
        }
        player.open_file(&file, 1100).unwrap();
        assert!(next(&player).as_slice()[0].b > 200);
        let audio = temp.path().join("audio.mp4");
        fs::write(&audio, include_bytes!("../../tests/fixtures/tones.mp4")).unwrap();
        player.set_volume(0);
        player.open_file(&audio, 0).unwrap();
        assert!(player.hardware.is_none());
        next(&player);
        player.open_file(&file, 0).unwrap();
        assert!(player.hardware.is_some());
        assert!(next(&player).as_slice()[0].r > 200);
    }
}
