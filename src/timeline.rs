//! Presentation of local seek data. No additional reader, decoder or file cache.
use crate::Cue;
use local_video_library::player::{Chapter, Frame};
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::sync::{Arc, Mutex};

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
                title: "Начало".into(),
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
                format!("Глава {}", i + 1)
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
// Only sample frames already being delivered by the player. A miss shows
// the time alone instead of passing off a distant frame as the seek target.
const SLOTS: usize = 96;
type Slot = Option<(i64, SharedPixelBuffer<Rgb8Pixel>)>;

#[derive(Clone, Default)]
pub struct Previews(Arc<Mutex<Vec<Slot>>>);

impl Previews {
    pub fn remember(&self, frame: &Frame, ms: i64, length: i64) {
        if length <= 0 || !(0..length).contains(&ms) || frame.width() == 0 || frame.height() == 0 {
            return;
        }
        let slot = (ms as f64 / length as f64 * SLOTS as f64) as usize;
        let mut slots = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slots.is_empty() {
            slots.resize(SLOTS, None);
        }
        let Some(cell) = slots.get_mut(slot) else {
            return;
        };
        if cell.is_some() {
            return;
        }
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
        *cell = Some((ms, sample));
    }

    pub fn lookup(&self, ms: i64) -> Image {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flatten()
            .min_by_key(|(t, _)| ms.abs_diff(*t))
            .filter(|(t, _)| ms.abs_diff(*t) <= 1200)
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
        assert_eq!(previews.lookup(1040).size().width, 224);
        assert_eq!(previews.lookup(1040).size().height, 126);
        assert_eq!(previews.lookup(3000).size().width, 0);
        assert_eq!(previews.0.lock().unwrap().len(), SLOTS);
    }

    #[test]
    fn new_video_cannot_reuse_previous_timeline_images() {
        let first = Previews::default();
        let frame = Frame::new(1080, 1920);
        first.remember(&frame, 4000, 30000);
        assert_eq!(first.lookup(4000).size().height, 126);
        let second = Previews::default();
        second.remember(&frame, 0, 0);
        second.remember(&Frame::new(0, 0), 4000, 30000);
        assert_eq!(second.lookup(4000).size().width, 0);
    }
}
