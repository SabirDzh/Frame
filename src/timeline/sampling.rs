//! A single silent reader for the visible part of the seek strip. Never seek
//! the playback decoder to make a thumbnail. No temporary files or indexing.
use super::Previews;
use crate::AppWindow;
use local_video_library::player::{State, VlcPlayer};
use slint::Weak;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// One current request, even if a trackpad produces hundreds of pointer events.
// An empty list cancels the gesture. None terminates the reader for this video.
type Pending = Arc<Mutex<Option<Vec<i64>>>>;
const READER_IDLE: Duration = Duration::from_secs(2);

pub struct Sampler {
    pending: Pending,
    wake: SyncSender<()>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for Sampler {
    fn drop(&mut self) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.wake.try_send(());
        if let Some(thread) = self.handle.take() {
            let _ = thread.join();
        }
    }
}

// Grid slots stay anchored to the file while the center moves between them.
fn targets(seconds: f32, step: f32, radius: i32, duration: f32) -> Vec<i64> {
    if !seconds.is_finite() || seconds < 0. || !duration.is_finite() || duration <= 0. {
        return Vec::new();
    }
    let last = ((duration * 1000.) as i64 - 1).max(0);
    let at = |s: f32| ((s * 1000.).round() as i64).clamp(0, last);
    let mut list = vec![at(seconds)];
    if step.is_finite() && step > 0. {
        let middle = (seconds / step).round();
        for distance in 0..=radius.clamp(0, 12) {
            for sign in [-1., 1.] {
                let t = (middle + sign * distance as f32) * step;
                if t >= 0. && t < duration && !list.contains(&at(t)) {
                    list.push(at(t));
                }
            }
        }
    }
    list
}

struct Reader {
    player: VlcPlayer,
    last: Option<super::Frame>,
}

// VLC 3 may display frame zero before applying a media start-time option.
// Pause a silent preview reader once and only accept a picture after the
// clock acknowledges the seek. No changes to the main player or its audio.
fn open_paused(path: &std::path::Path, wanted: &impl Fn() -> bool) -> Option<Reader> {
    let mut vlc = VlcPlayer::new_preview().ok()?;
    vlc.open_file(path, 0).ok()?;
    let start = Instant::now();
    let mut pausing = false;
    while wanted() && start.elapsed() < Duration::from_secs(3) {
        match vlc.state() {
            State::Playing if !pausing && vlc.take_frame().is_some() => {
                vlc.set_paused(true);
                pausing = true;
            }
            State::Paused => {
                return Some(Reader {
                    player: vlc,
                    last: None,
                });
            }
            State::Ended | State::Failed => return None,
            _ => {}
        }
        thread::sleep(Duration::from_millis(6));
    }
    None
}

fn read_at(reader: &mut Reader, ms: i64, wanted: &impl Fn() -> bool) -> Option<super::Frame> {
    let vlc = &mut reader.player;
    let nearby = vlc.position_ms().abs_diff(ms) <= 100;
    vlc.take_frame();
    vlc.seek_ms(ms);
    let start = Instant::now();
    // On the very first seek, VLC 3 may repaint the paused opening frame
    // after its clock has already advanced. Drain that initial display burst
    // before publishing. The same applies if the previous clock was
    // already within our tolerance before this seek was submitted.
    let settle = Duration::from_millis(if reader.last.is_none() || nearby {
        80
    } else {
        14
    });
    let mut wait = settle;
    let mut first = None;
    let mut latest = None;
    while wanted() && start.elapsed() < Duration::from_secs(3) {
        if matches!(vlc.state(), State::Failed | State::Ended) {
            break;
        }
        if vlc.position_ms().abs_diff(ms) <= 100 {
            if let Some(frame) = vlc.take_frame() {
                first.get_or_insert_with(Instant::now);
                // VLC can repaint the previous paused picture after reporting
                // the new time. Wait only for repeats, with a fixed deadline
                // from the first display so static scenes still complete.
                wait = if reader
                    .last
                    .as_ref()
                    .is_some_and(|old| old.as_bytes() == frame.as_bytes())
                {
                    Duration::from_millis(100)
                } else {
                    settle
                };
                latest = Some(frame);
            }
            if first.is_some_and(|t| t.elapsed() >= wait) {
                reader.last.clone_from(&latest);
                return latest;
            }
        } else {
            first = None;
            latest = None;
        }
        thread::sleep(Duration::from_millis(6));
    }
    None
}

// Make the last relevance check and insertion atomic with respect to the
// pointer callback. Notify Slint only after releasing both locks.
fn store_if_wanted(jobs: &Pending, cache: &Previews, ms: i64, frame: &super::Frame) -> bool {
    let latest = jobs.lock().unwrap_or_else(|e| e.into_inner());
    if !latest.as_ref().is_some_and(|job| job.contains(&ms)) {
        return false;
    }
    cache.insert(ms, frame);
    true
}

fn sample_batch(
    path: &std::path::Path,
    reader: &mut Option<Reader>,
    cache: &Previews,
    jobs: &Pending,
    batch: &[i64],
    notify: &impl Fn(),
) {
    let start = Instant::now();
    for &ms in batch {
        let wanted = || {
            start.elapsed() < Duration::from_secs(12)
                && jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|job| job.contains(&ms))
        };
        if !wanted() {
            break;
        }
        if cache
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closest(ms, 10)
            .is_some()
        {
            continue;
        }
        if reader.is_none() {
            *reader = open_paused(path, &wanted);
        }
        let Some(active_reader) = reader.as_mut() else {
            break;
        };
        // A moving pointer may supersede this seek. Give VLC a short
        // chance to finish it so the next request can use the same reader.
        let seek = Instant::now();
        let active = || {
            let latest = jobs.lock().unwrap_or_else(|e| e.into_inner());
            latest.as_ref().is_some_and(|job| {
                !job.is_empty()
                    && (job.contains(&ms) || seek.elapsed() < Duration::from_millis(120))
            }) && start.elapsed() < Duration::from_secs(12)
        };
        let Some(frame) = read_at(active_reader, ms, &active) else {
            // Never reuse a decoder with an unacknowledged seek in flight.
            *reader = None;
            break;
        };
        if !store_if_wanted(jobs, cache, ms, &frame) {
            break;
        }
        notify();
    }
}

// Block indefinitely when no file is open. Never poll an idle decoder.
fn wait_for_request<T>(
    requests: &mpsc::Receiver<()>,
    reader: &mut Option<T>,
    idle: Duration,
) -> bool {
    if reader.is_some() {
        match requests.recv_timeout(idle) {
            Ok(()) => return true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => *reader = None,
        }
    }
    requests.recv().is_ok()
}

impl Sampler {
    pub fn bind(path: PathBuf, cache: Previews, ui: &Weak<AppWindow>) -> Self {
        let notify = ui.clone();
        let sampler = Self::start(path, cache, move || {
            let _ = notify.upgrade_in_event_loop(|w| {
                w.set_preview_revision(w.get_preview_revision().wrapping_add(1));
            });
        });
        let (pending, wake) = (sampler.pending.clone(), sampler.wake.clone());
        let _ = ui.upgrade_in_event_loop(move |w| {
            w.on_request_samples(move |at, step, radius, length| {
                let mut latest = pending.lock().unwrap_or_else(|e| e.into_inner());
                if latest.is_some() {
                    *latest = Some(targets(at, step, radius, length));
                    let _ = wake.try_send(());
                }
            });
        });
        sampler
    }

    fn start(path: PathBuf, cache: Previews, notify: impl Fn() + Send + 'static) -> Self {
        let pending: Pending = Arc::new(Mutex::new(Some(Vec::new())));
        let (wake, requests) = mpsc::sync_channel(1);
        let jobs = pending.clone();
        let handle = thread::Builder::new()
            .name("seek-previews".into())
            .spawn(move || {
                let mut reader = None;
                while wait_for_request(&requests, &mut reader, READER_IDLE) {
                    let Some(batch) = jobs.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
                        break;
                    };
                    if batch.is_empty() {
                        reader = None;
                    } else {
                        sample_batch(&path, &mut reader, &cache, &jobs, &batch, &notify);
                    }
                }
            })
            .ok();
        Self {
            pending,
            wake,
            handle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precise_seek_keeps_a_warm_reader_then_releases_it_while_idle() {
        let (wake, requests) = mpsc::channel();
        let (guard, released) = mpsc::channel::<()>();
        let mut reader = Some(guard);
        wake.send(()).unwrap();
        assert!(wait_for_request(&requests, &mut reader, READER_IDLE));
        assert!(reader.is_some());
        let worker = thread::spawn(move || {
            assert!(wait_for_request(&requests, &mut reader, Duration::ZERO));
            assert!(reader.is_none());
            assert!(!wait_for_request(&requests, &mut reader, READER_IDLE));
        });
        assert_eq!(
            released.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        wake.send(()).unwrap();
        drop(wake);
        worker.join().unwrap();
    }

    #[test]
    fn precise_seek_discards_superseded_and_cancelled_frames() {
        let jobs = Arc::new(Mutex::new(Some(vec![2_000, 3_000])));
        let cache = Previews::default();
        let frame = super::super::Frame::new(8, 4);
        assert!(!store_if_wanted(&jobs, &cache, 1_000, &frame));
        assert!(store_if_wanted(&jobs, &cache, 2_000, &frame));
        *jobs.lock().unwrap() = Some(Vec::new());
        assert!(!store_if_wanted(&jobs, &cache, 3_000, &frame));
        *jobs.lock().unwrap() = None;
        assert!(!store_if_wanted(&jobs, &cache, 3_000, &frame));
        let data = cache.0.lock().unwrap();
        assert_eq!(data.requested.len(), 1);
        assert_eq!(data.requested[0].0, 2_000);
    }

    #[test]
    fn precise_seek_limits_the_visible_range_and_prioritizes_the_pointer() {
        assert_eq!(targets(5., 2., 2, 8.), [5000, 6000, 4000, 2000]);
        assert_eq!(targets(0., 1., 3, 2.), [0, 1000]);
        assert_eq!(targets(31., 0., 0, 30.), [29999]);
        assert!(targets(-1., 1., 4, 8.).is_empty());
        assert!(targets(f32::NAN, 1., 4, 8.).is_empty());
        assert!(targets(121., 10., i32::MAX, 600.).len() <= 26);
    }

    #[test]
    fn precise_seek_reads_distinct_unplayed_frames_and_stops() {
        use local_video_library::scanner::media_tools::MediaTools;
        let dir = crate::common::Temp::new();
        let file = dir.path().join("Кадры 1.mp4");
        let tools = std::env::var_os("LVL_TEST_TOOLS")
            .map(|dir| MediaTools::from_directory(std::path::Path::new(&dir)))
            .unwrap_or_else(|| MediaTools::installed().unwrap());
        let generated = std::process::Command::new(tools.ffmpeg)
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
                "testsrc2=size=480x270:rate=4:duration=6",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-n",
            ])
            .args([&file])
            .status()
            .unwrap();
        assert!(generated.success());
        let bytes = std::fs::read(&file).unwrap();
        let cache = Previews::default();
        let (tx, rx) = mpsc::channel();
        let sampler = Sampler::start(file.clone(), cache.clone(), move || tx.send(()).unwrap());
        let batch = targets(3., 1., 3, 6.);
        // First the hover, then the strip, using the same paused decoder.
        for request in [&batch[..1], &batch[1..]] {
            *sampler.pending.lock().unwrap() = Some(request.to_vec());
            sampler.wake.send(()).unwrap();
            for _ in request {
                rx.recv_timeout(Duration::from_secs(8)).unwrap();
            }
        }
        let pictures = cache.0.lock().unwrap();
        let samples = &pictures.requested;
        assert_eq!(samples.iter().map(|(ms, _)| *ms).collect::<Vec<_>>(), batch);
        for (i, (_, image)) in samples.iter().enumerate() {
            assert!(image.width() <= 224 && image.height() <= 126);
            assert!(
                samples
                    .iter()
                    .take(i)
                    .all(|(_, prev)| prev.as_slice() != image.as_slice())
            );
        }
        drop(pictures);
        *sampler.pending.lock().unwrap() = Some(targets(1.7, 0.2, 12, 6.));
        sampler.wake.send(()).unwrap();
        rx.recv_timeout(Duration::from_secs(8)).unwrap();
        drop(sampler);
        assert!(cache.0.lock().unwrap().requested.len() < batch.len() + 20);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
