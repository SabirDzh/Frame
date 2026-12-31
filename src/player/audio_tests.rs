use super::{State, VlcPlayer, ffi::Opaque};
use crate::common;
use std::{
    ffi::c_void,
    sync::Mutex,
    thread::sleep,
    time::{Duration, Instant},
};

const RATE: usize = 48_000;
type Samples = Mutex<Vec<i16>>;

// LibVLC's in-memory sink exercises the real audio decoders and mixer even
// on CI runners without speakers. Collect at most one second of mono S16N.
unsafe extern "C" fn receive(data: Opaque, pcm: *const c_void, count: u32, _: i64) {
    if pcm.is_null() || count == 0 {
        return;
    }
    // SAFETY: the player is destroyed before the boxed sink. LibVLC provides
    // count frames in the exact mono format configured below.
    let sink = unsafe { &*data.cast::<Samples>() };
    let mut samples = sink.lock().unwrap_or_else(|e| e.into_inner());
    let n = (count as usize).min(RATE - samples.len());
    samples.extend_from_slice(unsafe { std::slice::from_raw_parts(pcm.cast::<i16>(), n) });
}

fn wait_until(player: &VlcPlayer, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            !matches!(player.state(), State::Failed | State::Ended)
                && start.elapsed() < Duration::from_secs(12),
            "audio did not arrive, player state {:?}",
            player.state()
        );
        sleep(Duration::from_millis(10));
    }
}

fn check_tone(player: &VlcPlayer, sink: &Samples, expected: f64) {
    // Allow old buffers from a track or gain change to drain.
    sleep(Duration::from_millis(180));
    sink.lock().unwrap().clear();
    wait_until(player, || sink.lock().unwrap().len() >= RATE / 4);
    let samples = sink.lock().unwrap();
    let peak = samples.iter().map(|x| x.unsigned_abs()).max().unwrap();
    if expected == 0. {
        assert!(peak <= 1, "mute left samples with peak {peak}");
        return;
    }
    assert!(peak > 30, "unexpectedly quiet audio, peak {peak}");
    // Count positive-going zero crossings with hysteresis for AAC noise.
    let mut negative = false;
    let mut cycles = 0;
    for &sample in samples.iter() {
        if sample < -10 {
            negative = true;
        } else if sample > 10 && negative {
            cycles += 1;
            negative = false;
        }
    }
    let hz = f64::from(cycles) * RATE as f64 / samples.len() as f64;
    assert!(
        (hz - expected).abs() < 25.,
        "expected {expected}, heard {hz}"
    );
}

fn capture(player: &mut VlcPlayer) -> Box<Samples> {
    let sink = Box::new(Samples::new(Vec::with_capacity(RATE)));
    player.init_software().unwrap();
    let raw = player.software.as_ref().unwrap().player;
    // SAFETY: the boxed sink outlives the player, and receive only takes
    // shared references to it. Drop stops LibVLC synchronously.
    unsafe {
        (player.api.audio_set_callbacks)(
            raw,
            receive,
            None,
            None,
            None,
            None,
            std::ptr::from_ref(&*sink).cast_mut().cast(),
        );
        (player.api.audio_set_format)(raw, c"S16N".as_ptr(), RATE as u32, 1);
    }
    sink
}

fn test_player(mut player: VlcPlayer) -> (common::Temp, Box<Samples>, VlcPlayer) {
    let temp = common::Temp::new();
    let sink = capture(&mut player);
    let file = temp.path().join("tones.mp4");
    std::fs::write(&file, include_bytes!("../../tests/fixtures/tones.mp4")).unwrap();
    player.open_file(&file, 0).unwrap();
    wait_until(&player, || player.take_frame().is_some());
    (temp, sink, player)
}

#[test]
fn card_preview_only_decodes_audio_on_request() {
    let (_temp, sink, mut player) = test_player(VlcPlayer::new_card_preview().unwrap());
    wait_until(&player, || player.position_ms() > 350);
    assert_eq!(player.audio_track(), -1);
    assert!(sink.lock().unwrap().is_empty());
    let track = player.audio_tracks()[0].id;
    assert!(player.set_audio_track(track));
    check_tone(&player, &sink, 440.);
    assert!(player.set_audio_track(-1));
    wait_until(&player, || player.audio_track() == -1);
    sleep(Duration::from_millis(150));
    sink.lock().unwrap().clear();
    let then = player.position_ms();
    wait_until(&player, || player.position_ms() > then + 350);
    assert!(sink.lock().unwrap().is_empty());
    assert!(player.set_audio_track(track));
    check_tone(&player, &sink, 440.);
}

#[test]
fn decodes_two_distinct_audio_tracks_and_mutes() {
    let (_temp, sink, mut player) = test_player(VlcPlayer::new().unwrap());
    let tracks = player.audio_tracks();
    assert_eq!(tracks.len(), 2);
    check_tone(&player, &sink, 440.);
    assert!(player.set_volume(0));
    check_tone(&player, &sink, 0.);
    assert!(player.set_volume(100));
    assert!(player.set_audio_track(tracks[1].id));
    wait_until(&player, || player.audio_track() == tracks[1].id);
    check_tone(&player, &sink, 880.);
}

#[test]
fn audio_effects_change_real_pcm_and_switch_off_cleanly() {
    let (_temp, sink, mut player) = test_player(VlcPlayer::new().unwrap());
    assert_eq!(player.audio_features(), (true, true));
    let second = player.audio_tracks()[1].id;
    assert!(player.set_audio_track(second));
    wait_until(&player, || player.audio_track() == second);
    check_tone(&player, &sink, 880.);
    let measure = |player: &VlcPlayer| {
        sleep(Duration::from_millis(330));
        sink.lock().unwrap().clear();
        wait_until(player, || sink.lock().unwrap().len() >= RATE / 5);
        let s = sink.lock().unwrap();
        (s.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / s.len() as f64).sqrt()
    };
    let original = measure(&player);
    let volume = player.volume();
    let mut readings = Vec::new();
    for (level, voice) in [(true, false), (false, true), (true, true), (false, false)] {
        assert!(player.set_audio_effects(level, voice));
        let relative = measure(&player) / original;
        eprintln!("880 Hz level={level} voice={voice} rms={relative:.3}");
        readings.push(relative);
        assert_eq!(player.volume(), volume);
    }
    assert!(readings[0] > 1.08);
    assert!(readings[1] > 1.05);
    assert!(readings[2] > readings[1]);
    assert!((readings[3] - 1.).abs() < 0.08);
}

// Optional external speech fixture. No network request or user sound output.
#[test]
fn vot_mp3_decodes_into_memory() {
    let Some(path) = std::env::var_os("LVL_TEST_VOT_MP3") else {
        return;
    };
    let voice = super::VoiceSource::read(&std::path::PathBuf::from(path)).unwrap();
    let mut player = VlcPlayer::create(super::Output::Voice).unwrap();
    let sink = capture(&mut player);
    player.open_voice(&voice, 1000).unwrap();
    wait_until(&player, || player.position_ms() > 1400);
    eprintln!(
        "VOT mp3: time={} length={} expected={:?}",
        player.position_ms(),
        player.duration_ms(),
        voice.duration_ms
    );
    assert!(sink.lock().unwrap().iter().any(|s| s.unsigned_abs() > 30));
    player.set_paused(true);
    wait_until(&player, || player.state() == State::Paused);
    player.seek_ms(5000);
    assert!(player.set_rate(1.5));
    player.set_paused(false);
    wait_until(&player, || player.position_ms() > 5100);
    assert!((player.rate() - 1.5).abs() < 0.01);
}
