#[path = "../../tests/common/mod.rs"]
mod common;
use super::{State, VlcPlayer, ffi::Opaque};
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

#[test]
fn decodes_two_distinct_audio_tracks_and_mutes() {
    let temp = common::Temp::new();
    let sink = Box::new(Samples::new(Vec::with_capacity(RATE)));
    let mut player = VlcPlayer::new().unwrap();
    // SAFETY: the boxed sink outlives the player, and receive only takes
    // shared references to it. Drop stops LibVLC synchronously.
    unsafe {
        (player.api.audio_set_callbacks)(
            player.player,
            receive,
            None,
            None,
            None,
            None,
            std::ptr::from_ref(&*sink).cast_mut().cast(),
        );
        (player.api.audio_set_format)(player.player, c"S16N".as_ptr(), RATE as u32, 1);
    }
    let file = temp.path().join("tones.mp4");
    std::fs::write(&file, include_bytes!("../../tests/fixtures/tones.mp4")).unwrap();
    player.open_file(&file, 0).unwrap();
    wait_until(&player, || !sink.lock().unwrap().is_empty());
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
