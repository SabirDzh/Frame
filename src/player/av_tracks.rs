//! AVFoundation audio timebase and plain text captions. All calls on one
//! handle are serialized by the playback clock mutex.
use super::{Output, Track};
use crate::{locale::tr, scanner::subtitles};
use std::{
    ffi::{CStr, c_void},
    path::Path,
    ptr::NonNull,
};

type Handle = *mut c_void;
unsafe extern "C" {
    fn frame_streams_open(reader: Handle) -> Handle;
    fn frame_streams_close(streams: Handle);
    fn frame_stream_info(
        streams: Handle,
        sound: bool,
        index: i32,
        name: *mut u8,
        size: usize,
    ) -> i32;
    fn frame_voice_attach(streams: Handle, uri: *const std::ffi::c_char, volume: f32) -> bool;
    fn frame_voice_volume(streams: Handle, volume: f32);
    fn frame_voice_time(streams: Handle) -> f64;
    fn frame_audio_effects(streams: Handle, level: bool, voice: bool);
    fn frame_audio_volume(streams: Handle, volume: f32);
    fn frame_audio_time(streams: Handle) -> f64;
    fn frame_audio_failed(streams: Handle) -> bool;
    fn frame_audio_rate(streams: Handle, rate: f32);
    fn frame_audio_pause(streams: Handle);
    fn frame_audio_start(streams: Handle, index: i32, at: f64, rate: f32) -> bool;
    fn frame_caption(streams: Handle, index: i32, at: f64, dst: *mut u8, size: usize);
}

#[derive(Clone, Copy)]
pub(super) struct Mix {
    pub volume: i32,
    pub level: bool,
    pub voice: bool,
}

impl Default for Mix {
    fn default() -> Self {
        Self {
            volume: 100,
            level: false,
            voice: false,
        }
    }
}

pub(super) struct Streams {
    handle: NonNull<c_void>,
    pub audio: Vec<Track>,
    pub subtitles: Vec<Track>,
    pub sound: i32,
    pub text: i32,
    adjacent: Vec<subtitles::Track>,
}

// SAFETY: native metadata and controls are owned by one clock. Its serial
// audio queue never calls Rust, and is drained before the native release.
unsafe impl Send for Streams {}
impl Drop for Streams {
    fn drop(&mut self) {
        unsafe { frame_streams_close(self.handle.as_ptr()) }
    }
}

fn plain_text(bytes: &[u8]) -> String {
    CStr::from_bytes_until_nul(bytes)
        .ok()
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

impl Streams {
    pub(super) fn open(reader: Handle, path: &Path, output: Output, mix: Mix) -> Option<Self> {
        // SAFETY: the live video reader lends its validated local asset.
        // The returned handle independently retains the asset.
        let handle = NonNull::new(unsafe { frame_streams_open(reader) })?;
        let mut streams = Self {
            handle,
            audio: vec![],
            subtitles: vec![],
            sound: -1,
            text: -1,
            adjacent: subtitles::adjacent(path),
        };
        for sound in [true, false] {
            for id in 0..64 {
                let mut language = [0; 128];
                let enabled = unsafe {
                    frame_stream_info(
                        handle.as_ptr(),
                        sound,
                        id,
                        language.as_mut_ptr(),
                        language.len(),
                    )
                };
                if enabled < 0 {
                    break;
                }
                let language = plain_text(&language);
                let kind = if sound {
                    tr("Звук", "Audio")
                } else {
                    tr("Субтитры", "Subtitles")
                };
                let mut name = format!("{} {}", kind, id + 1);
                if !language.is_empty() {
                    name.push_str(" · ");
                    name.push_str(&language);
                }
                if sound {
                    streams.audio.push(Track { id, name });
                    if output == Output::Player && streams.sound == -1 && enabled > 0 {
                        streams.sound = id;
                    }
                } else {
                    streams.subtitles.push(Track { id, name });
                }
            }
        }
        if output == Output::Player && streams.sound == -1 && !streams.audio.is_empty() {
            streams.sound = 0;
        }
        for external in &streams.adjacent {
            streams.subtitles.push(Track {
                id: streams.subtitles.len() as i32,
                name: external.label.clone(),
            });
        }
        streams.volume(mix.volume);
        streams.effects(mix.level, mix.voice);
        Some(streams)
    }

    pub(super) fn attach_voice(&self, uri: Option<&CStr>, level: i32) -> bool {
        // SAFETY: the owner serialized both audio queues and the URL is copied synchronously.
        unsafe {
            frame_voice_attach(
                self.handle.as_ptr(),
                uri.map_or(std::ptr::null(), CStr::as_ptr),
                level as f32 / 100.,
            )
        }
    }
    pub(super) fn voice_time(&self) -> Option<i64> {
        let t = unsafe { frame_voice_time(self.handle.as_ptr()) };
        (t >= 0. && t.is_finite()).then_some((t * 1000.).round() as i64)
    }
    pub(super) fn voice_volume(&self, level: i32) {
        unsafe { frame_voice_volume(self.handle.as_ptr(), level as f32 / 100.) }
    }

    pub(super) fn effects(&self, level: bool, voice: bool) {
        unsafe { frame_audio_effects(self.handle.as_ptr(), level, voice) }
    }

    pub(super) fn volume(&self, volume: i32) {
        unsafe { frame_audio_volume(self.handle.as_ptr(), volume as f32 / 100.) }
    }

    pub(super) fn set_rate(&self, rate: f32) {
        if self.sound >= 0 {
            unsafe { frame_audio_rate(self.handle.as_ptr(), rate) }
        }
    }

    pub(super) fn pause(&self) {
        if self.sound >= 0 {
            unsafe { frame_audio_pause(self.handle.as_ptr()) }
        }
    }

    pub(super) fn start(&self, at: f64, rate: f32) -> bool {
        self.sound < 0 || unsafe { frame_audio_start(self.handle.as_ptr(), self.sound, at, rate) }
    }

    pub(super) fn failed(&self) -> bool {
        self.sound >= 0 && unsafe { frame_audio_failed(self.handle.as_ptr()) }
    }

    pub(super) fn time(&self) -> Option<f64> {
        if self.sound < 0 {
            return None;
        }
        let seconds = unsafe { frame_audio_time(self.handle.as_ptr()) };
        seconds.is_finite().then_some(seconds.max(0.))
    }

    pub(super) fn caption(&self, ms: i64) -> String {
        if self.text < 0 {
            return String::new();
        }
        let embedded = self.subtitles.len() - self.adjacent.len();
        if self.text as usize >= embedded {
            let cues = &self.adjacent[self.text as usize - embedded].cues;
            let end = cues.partition_point(|c| c.start <= ms);
            return cues[..end]
                .last()
                .filter(|c| ms < c.end)
                .map(|c| c.text.clone())
                .unwrap_or_default();
        }
        let mut bytes = [0; 8193];
        // SAFETY: the only pointer lent to the reader is the bounded output.
        unsafe {
            frame_caption(
                self.handle.as_ptr(),
                self.text,
                ms as f64 / 1000.,
                bytes.as_mut_ptr(),
                bytes.len(),
            )
        };
        plain_text(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        common::Temp,
        player::{State, VlcPlayer},
    };
    use std::{
        fs,
        thread::sleep,
        time::{Duration, Instant},
    };

    fn wait_picture(p: &VlcPlayer) -> crate::player::Frame {
        let start = Instant::now();
        loop {
            if let Some(frame) = p.take_frame() {
                return frame;
            }
            assert!(!matches!(p.state(), State::Failed | State::Ended));
            assert!(start.elapsed() < Duration::from_secs(5));
            sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn video_toolbox_audio_clock_and_timed_text_survive_seeks_and_switches() {
        let dir = Temp::new();
        let file = dir.path().join("Дорожки #1.mp4");
        let bytes = include_bytes!("../../tests/fixtures/streams.mp4");
        fs::write(&file, bytes).unwrap();
        fs::write(
            file.with_extension("srt"),
            "1\n00:00:00,800 --> 00:00:01,900\nРядом\n",
        )
        .unwrap();
        let mut p = VlcPlayer::new().unwrap();
        p.set_volume(0);
        p.open_file(&file, 0).unwrap();
        let red = wait_picture(&p);
        assert!(red.as_slice()[0].r > 200);
        if p.hardware.is_none() {
            assert!(std::env::var_os("LVL_TEST_REQUIRE_VT").is_none());
            return;
        }
        assert_eq!(p.volume(), 0);
        assert_eq!(p.audio_tracks().len(), 2);
        assert_eq!(p.audio_track(), 0);
        assert!(!p.set_audio_track(42));
        assert_eq!(p.subtitle_tracks().len(), 3);
        assert!(!p.set_subtitle_track(2));
        assert!(p.set_subtitle_track(0));
        assert_eq!(p.caption(60), "");
        assert_eq!(p.caption(500), "Красный");
        assert_eq!(p.caption(950), "");
        assert_eq!(p.caption(1200), "Blue");
        assert_eq!(p.caption(250), "Красный");
        assert!(p.set_subtitle_track(1));
        assert_eq!(p.caption(1200), "Рядом");
        assert!(p.set_subtitle_track(-1));
        assert!(p.caption(1200).is_empty());
        p.set_paused(true);
        p.seek_ms(1150);
        let blue = wait_picture(&p);
        assert!(blue.as_slice()[0].b > 200);
        assert!(p.set_audio_track(1));
        assert_eq!(p.audio_track(), 1);
        assert!(p.set_rate(1.5));
        assert!(p.set_subtitle_track(0));
        p.set_quality(5, true);
        let scaled = wait_picture(&p);
        assert_eq!((scaled.width(), scaled.height()), (1280, 720));
        assert!(scaled.as_slice()[0].b > 200);
        assert_eq!((p.audio_track(), p.subtitle_track()), (1, 0));
        assert_eq!(p.caption(1150), "Blue");
        assert_eq!(p.rate(), 1.5);
        assert_eq!(p.state(), State::Paused);
        p.set_quality(0, false);
        wait_picture(&p);
        sleep(Duration::from_millis(80));
        assert_eq!(p.position_ms(), 1150);
        p.set_paused(false);
        sleep(Duration::from_millis(180));
        assert!((1290..1700).contains(&p.position_ms()));
        assert!(p.set_audio_track(0));
        p.seek_ms(25);
        assert!(wait_picture(&p).as_slice()[0].r > 200);
        assert!(p.set_audio_effects(true, true));
        assert_eq!(p.volume(), 0);
        wait_picture(&p);
        assert!(p.set_audio_effects(false, false));
        assert!(p.set_audio_track(-1));
        let at = p.position_ms();
        sleep(Duration::from_millis(80));
        assert!(p.position_ms() > at);
        assert!(p.set_audio_track(1));
        assert!(p.set_rate(1.));
        assert_eq!(p.state(), State::Playing);
        assert_eq!(fs::read(&file).unwrap(), bytes.as_slice());
    }

    #[test]
    fn video_toolbox_previews_do_not_autoplay_sound_or_open_linked_captions() {
        let dir = Temp::new();
        let file = dir.path().join("preview.mp4");
        fs::write(&file, include_bytes!("../../tests/fixtures/streams.mp4")).unwrap();
        fs::write(
            dir.path().join("other.vtt"),
            "WEBVTT\n\n00:00.100 --> 00:01.900\nHidden",
        )
        .unwrap();
        std::os::unix::fs::symlink(dir.path().join("other.vtt"), file.with_extension("vtt"))
            .unwrap();
        let mut p = VlcPlayer::new_card_preview().unwrap();
        p.set_volume(0);
        p.open_file(&file, 0).unwrap();
        wait_picture(&p);
        if p.hardware.is_none() {
            assert!(std::env::var_os("LVL_TEST_REQUIRE_VT").is_none());
            return;
        }
        assert_eq!(p.audio_track(), -1);
        assert_eq!(p.subtitle_track(), -1);
        assert_eq!(p.subtitle_tracks().len(), 2);
        assert!(p.set_audio_track(0));
        wait_picture(&p);
        assert!(p.set_audio_track(-1));
        let mut sampler = VlcPlayer::new_preview().unwrap();
        sampler.open_file(&file, 1150).unwrap();
        assert!(wait_picture(&sampler).as_slice()[0].b > 200);
        assert!(sampler.audio_tracks().is_empty());
        assert_eq!(sampler.audio_track(), -1);
    }
}
