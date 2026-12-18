//! Seek data for one video. The two sets of samples share a fixed memory budget.
mod sampling;
use crate::Cue;
use local_video_library::locale::tr;
use local_video_library::player::{Chapter, Frame};
pub use sampling::Sampler;
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub fn clock(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let minutes = seconds / 60;
    if minutes < 60 {
        format!("{minutes}:{:02}", seconds % 60)
    } else {
        format!("{}:{:02}:{:02}", minutes / 60, minutes % 60, seconds % 60)
    }
}

pub fn normalize(mut chapters: Vec<Chapter>, length: i64) -> Vec<Chapter> {
    chapters.retain(|c| (0..length).contains(&c.start_ms));
    chapters.sort_by_key(|c| c.start_ms);
    chapters.dedup_by_key(|c| c.start_ms);
    if chapters.len() < 2 {
        return Vec::new();
    }
    if chapters[0].start_ms > 0 {
        chapters.insert(
            0,
            Chapter {
                start_ms: 0,
                title: tr("Начало", "Start").into(),
            },
        );
    }
    chapters
}

pub fn cues(chapters: Vec<Chapter>, length: i64) -> Vec<Cue> {
    chapters
        .into_iter()
        .enumerate()
        .map(|(i, chapter)| Cue {
            label: if chapter.title.trim().is_empty() {
                format!("{} {}", tr("Глава", "Chapter"), i + 1)
            } else {
                chapter.title
            }
            .into(),
            fraction: chapter.start_ms as f32 / length.max(1) as f32,
            time: clock(chapter.start_ms).into(),
        })
        .collect()
}

// The decoder makes every frame opaque. Keep only the three color bytes
// in each of the 96 samples (at most 224 * 126 pixels each).
const SLOTS: usize = 96;
const ON_DEMAND: usize = 32;
type Sample = (i64, SharedPixelBuffer<Rgb8Pixel>);

#[derive(Default)]
struct Cache {
    playback: Vec<Option<Sample>>,
    requested: VecDeque<Sample>,
}

impl Cache {
    fn closest(&self, ms: i64, tolerance: u64) -> Option<&Sample> {
        self.requested
            .iter()
            .chain(self.playback.iter().flatten())
            .min_by_key(|(t, _)| ms.abs_diff(*t))
            .filter(|(t, _)| ms.abs_diff(*t) <= tolerance)
    }
}

#[derive(Clone, Default)]
pub struct Previews(Arc<Mutex<Cache>>);

impl Previews {
    pub fn remember(&self, frame: &Frame, ms: i64, length: i64) {
        if length <= 0 || !(0..length).contains(&ms) || frame.width() == 0 || frame.height() == 0 {
            return;
        }
        let slot = (ms as f64 / length as f64 * (SLOTS - ON_DEMAND) as f64) as usize;
        let mut data = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let slots = &mut data.playback;
        if slots.is_empty() {
            slots.resize(SLOTS - ON_DEMAND, None);
        }
        let Some(cell) = slots.get_mut(slot) else {
            return;
        };
        if cell.is_some() {
            return;
        }
        *cell = Some((ms, Self::shrink(frame)));
    }

    fn shrink(frame: &Frame) -> SharedPixelBuffer<Rgb8Pixel> {
        let (w, h) = (frame.width(), frame.height());
        let scale = (224.0 / w as f32).min(126.0 / h as f32).min(1.0);
        let width = ((w as f32 * scale).round() as u32).max(1);
        let height = ((h as f32 * scale).round() as u32).max(1);
        let mut sample = SharedPixelBuffer::new(width, height);
        for (y, row) in sample
            .make_mut_slice()
            .chunks_exact_mut(width as usize)
            .enumerate()
        {
            let start = y * h as usize / height as usize * w as usize;
            for (x, pixel) in row.iter_mut().enumerate() {
                let p = frame.as_slice()[start + x * w as usize / width as usize];
                *pixel = Rgb8Pixel::new(p.r, p.g, p.b);
            }
        }
        sample
    }

    fn insert(&self, ms: i64, frame: &Frame) {
        let sample = Self::shrink(frame);
        let mut data = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if data.requested.len() == ON_DEMAND {
            data.requested.pop_front();
        }
        data.requested.push_back((ms, sample));
    }

    pub fn lookup(&self, ms: i64, tolerance: u64) -> Image {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closest(ms, tolerance.min(1200))
            .map(|(_, sample)| Image::from_rgb8(sample.clone()))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn player_clock_has_no_redundant_hours() {
        for (ms, expected) in [
            (-1, "0:00"),
            (61099, "1:01"),
            (2622000, "43:42"),
            (3600000, "1:00:00"),
            (36983000, "10:16:23"),
        ] {
            assert_eq!(clock(ms), expected);
        }
    }

    #[test]
    fn chapter_seek_points_are_sorted_unique_and_in_bounds() {
        let input = [7500, 1000, -1, 1000, 12000].map(|start_ms| Chapter {
            start_ms,
            title: String::new(),
        });
        let markers = cues(normalize(input.into(), 10000), 10000);
        assert_eq!(
            markers.iter().map(|c| c.fraction).collect::<Vec<_>>(),
            [0., 0.1, 0.75]
        );
        assert_eq!(markers[0].label, "Начало");
        assert_eq!(markers[2].time, "0:07");
        assert!(
            normalize(
                vec![Chapter {
                    start_ms: 0,
                    title: "".into()
                }],
                0
            )
            .is_empty()
        );
    }

    #[test]
    fn seek_preview_is_bounded_and_never_uses_a_distant_frame() {
        let previews = Previews::default();
        let frame = Frame::new(1920, 1080);
        previews.remember(&frame, 1000, 60000);
        assert_eq!(previews.lookup(1040, 1200).size().width, 224);
        assert_eq!(previews.lookup(1040, 1200).size().height, 126);
        assert_eq!(previews.lookup(3000, 1200).size().width, 0);
        for i in 0..50 {
            previews.insert(i * 100, &frame);
        }
        assert_eq!(previews.lookup(0, 10).size().width, 0);
        assert_eq!(previews.lookup(4900, 10).size().width, 224);
        let cache = previews.0.lock().unwrap();
        assert_eq!(cache.playback.len() + cache.requested.len(), SLOTS);
    }

    #[test]
    fn new_video_cannot_reuse_previous_timeline_images() {
        let first = Previews::default();
        let frame = Frame::new(1080, 1920);
        first.remember(&frame, 4000, 30000);
        assert_eq!(first.lookup(4000, 1200).size().height, 126);
        let second = Previews::default();
        second.remember(&frame, 0, 0);
        second.remember(&Frame::new(0, 0), 4000, 30000);
        assert_eq!(second.lookup(4000, 1200).size().width, 0);
    }
}
