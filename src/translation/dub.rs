//! Prefer the original audio renderer’s clock. With LibVLC use a second
//! audio-only player and stop it whenever the video jumps to another time.
use local_video_library::{
    locale::tr,
    player::{State, Track, VlcPlayer, VoiceSource},
};
use std::time::{Duration, Instant};

pub const VOT_AUDIO: i32 = -3;

#[derive(Default)]
pub struct Dub {
    track: Option<(VoiceSource, String)>,
    player: Option<VlcPlayer>,
    level: Option<i32>,
    sync_at: Option<Instant>,
    native: bool,
    last_video: Option<(i64, Instant)>,
}

impl Dub {
    pub fn level(&self) -> Option<i32> {
        self.level
    }
    pub fn tracks(&self, tracks: &mut Vec<Track>) {
        if let Some((_, label)) = &self.track {
            if tracks.is_empty() {
                tracks.push(Track {
                    id: -1,
                    name: tr("Без звука", "Silent").into(),
                });
            }
            tracks.push(Track {
                id: VOT_AUDIO,
                name: label.clone(),
            });
        }
    }

    pub fn attach(&mut self, source: VoiceSource, name: String, video: &mut VlcPlayer) {
        self.track = Some((source, name));
        self.select(video, true);
    }
    pub fn select(&mut self, video: &mut VlcPlayer, on: bool) {
        if on && self.track.is_some() {
            let level = self.level.unwrap_or_else(|| match video.volume() {
                v if v >= 0 => v.min(100),
                _ => 100,
            });
            self.level = Some(level);
            video.set_volume(level / 4);
            self.reset();
            self.native = video.attach_voice(self.track.as_ref().map(|t| &t.0), level);
        } else if let Some(level) = self.level.take() {
            self.reset();
            if std::mem::take(&mut self.native) {
                video.attach_voice(None, 0);
            }
            video.set_volume(level);
        }
    }
    pub fn set_volume(&mut self, video: &mut VlcPlayer, level: i32) -> bool {
        if self.level.is_some() {
            self.level = Some(level);
            if self.native {
                video.voice_volume(level);
            }
            if let Some(p) = &mut self.player {
                p.set_volume(level);
            }
            video.set_volume(level / 4)
        } else {
            video.set_volume(level)
        }
    }
    pub fn reset(&mut self) {
        self.player = None;
        self.sync_at = None;
        self.last_video = None;
    }
    pub fn pause(&mut self) {
        self.last_video = None;
        if let Some(p) = &mut self.player {
            if p.state() == State::Playing {
                p.set_paused(true);
            } else if p.state() != State::Paused {
                self.reset();
            }
        }
    }
    // Called with the normal playback update, not on a separate timer.
    pub fn follow(&mut self, video: &mut VlcPlayer, ms: i64, playing: bool) -> bool {
        let Some(level) = self.level else {
            return true;
        };
        if self.native {
            return video.voice_time().is_some();
        }
        if !playing {
            self.pause();
            return true;
        }
        // LibVLC exposes the requested time before the demuxer has caught
        // up. Especially with long GOPs, Playing alone can precede playback
        // by seconds. Do not speak while waiting at the seek target.
        let (previous, changed) = *self.last_video.get_or_insert_with(|| (ms, Instant::now()));
        if ms < previous || (ms == previous && changed.elapsed() > Duration::from_millis(650)) {
            self.reset();
            self.last_video = Some((ms, Instant::now()));
            return true;
        }
        if ms == previous && self.player.is_none() {
            return true;
        }
        if ms > previous {
            self.last_video = Some((ms, Instant::now()));
        }
        let Some((source, _)) = &self.track else {
            return false;
        };
        let rate = video.rate();
        if source.duration_ms.is_some_and(|end| ms >= end) {
            self.reset();
            return true;
        }
        if self.player.is_none() {
            self.player = source.play(ms, level, rate).ok();
            self.sync_at = Some(Instant::now());
        }
        let Some(p) = &mut self.player else {
            return false;
        };
        match p.state() {
            State::Failed => return false,
            State::Ended => return ms + 2000 >= video.duration_ms(),
            State::Opening => {
                return self
                    .sync_at
                    .is_none_or(|t| t.elapsed() < Duration::from_secs(8));
            }
            State::Paused => {
                p.seek_ms(ms);
                p.set_paused(false);
                self.sync_at = Some(Instant::now());
            }
            State::Playing => {}
        }
        if (p.rate() - rate).abs() > 0.01 {
            p.set_rate(rate);
        }
        if p.volume() != level {
            p.set_volume(level);
        }
        if video.volume() != level / 4 {
            video.set_volume(level / 4);
        }
        // VLC reports position in steps (~250 ms). Avoid correcting that
        // quantization as drift, especially during accelerated playback.
        if self
            .sync_at
            .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
            && p.position_ms().abs_diff(ms) > (360. * rate.max(1.)) as u64
        {
            p.seek_ms(ms);
            self.sync_at = Some(Instant::now());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, thread::sleep};

    #[test]
    fn vot_follows_video_clock_pause_seek_rate_and_teardown() {
        let (Some(mp3), Some(video)) = (
            std::env::var_os("LVL_TEST_VOT_MP3"),
            std::env::var_os("LVL_TEST_VOT_VIDEO"),
        ) else {
            return;
        };
        let source = VoiceSource::read(&PathBuf::from(mp3)).unwrap();
        let mut main = VlcPlayer::new().unwrap();
        main.set_volume(0);
        main.open_file(&PathBuf::from(video), 0).unwrap();
        let mut dub = Dub::default();
        let now = Instant::now();
        while main.state() != State::Playing || main.position_ms() < 100 {
            assert!(now.elapsed() < Duration::from_secs(5));
            main.take_frame();
            sleep(Duration::from_millis(10));
        }
        main.set_volume(0);
        dub.attach(source, "VOT · RU".into(), &mut main);
        assert_eq!(dub.level(), Some(0));
        let mut tracks = main.audio_tracks();
        dub.tracks(&mut tracks);
        assert_eq!(tracks.last().unwrap().id, VOT_AUDIO);
        if std::env::var_os("LVL_TEST_REQUIRE_VT").is_some() {
            assert!(dub.native);
        }
        for (rate, start_ms) in [(1., 1100), (0.5, 5800), (1.5, 2400), (2., 8700)] {
            dub.reset();
            main.seek_ms(start_ms);
            assert!(main.set_rate(rate));
            let seek = Instant::now();
            let mut last = -1;
            let mut offsets = Vec::new();
            let mut running = None;
            let mut previously_seen = None;
            let mut moved_at = seek;
            loop {
                main.take_frame();
                let ms = main.position_ms();
                if previously_seen != Some(ms) {
                    moved_at = Instant::now();
                    previously_seen = Some(ms);
                }
                assert!(
                    seek.elapsed() < Duration::from_secs(8),
                    "clock did not advance at {rate}x, video={ms}"
                );
                let playing = main.state() == State::Playing;
                assert!(dub.follow(&mut main, ms, playing));
                let audio = if dub.native {
                    main.voice_time().unwrap()
                } else if let Some(p) = &dub.player {
                    assert!(ms != start_ms, "voice started before video advanced");
                    p.position_ms()
                } else {
                    sleep(Duration::from_millis(12));
                    continue;
                };
                let elapsed = running.get_or_insert_with(Instant::now).elapsed();
                let changed = audio != last;
                last = audio;
                if changed && audio > 0 && elapsed > Duration::from_millis(400) {
                    assert!((dub.player.as_ref().unwrap_or(&main).rate() - rate).abs() < 0.01);
                    // The two asynchronous LibVLC clocks update about four
                    // times a second. Compare at the same wall-clock instant.
                    let lag = if dub.native {
                        0
                    } else {
                        moved_at.elapsed().as_millis() as i64
                    };
                    offsets.push(((audio - ms) as f32 / rate) as i64 - lag);
                }
                if elapsed >= Duration::from_millis(2100) {
                    break;
                }
                sleep(Duration::from_millis(12));
            }
            let max = offsets.iter().map(|d| d.abs()).max().unwrap();
            eprintln!(
                "VOT native={} {rate}x, video={} ms, {} clock samples, max |offset|={max}ms",
                dub.native,
                main.position_ms(),
                offsets.len()
            );
            assert!(offsets.len() >= 3 && max < if dub.native { 40 } else { 350 });
            assert!(main.position_ms() > start_ms + (rate * 1400.) as i64);
            main.set_paused(true);
            dub.pause();
            sleep(Duration::from_millis(120));
            let p = dub.player.as_ref().unwrap_or(&main);
            assert_eq!(p.state(), State::Paused);
            let held = p.position_ms();
            sleep(Duration::from_millis(150));
            assert_eq!(p.position_ms(), held);
            main.set_paused(false);
            let pos = main.position_ms();
            assert!(dub.follow(&mut main, pos, true));
            sleep(Duration::from_millis(90));
            assert_eq!(dub.player.as_ref().unwrap_or(&main).state(), State::Playing);
        }
        dub.select(&mut main, false);
        assert!(dub.player.is_none() && dub.level().is_none() && main.voice_time().is_none());
        assert_eq!(main.volume(), 0);
    }
}
