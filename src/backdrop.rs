//! A soft, dim copy of the current decoded picture for uncovered window edges.
//! Keep the cost independent of the decoder and window resolutions.
use local_video_library::player::Frame;
use slint::{Rgb8Pixel, SharedPixelBuffer};

const WIDTH: usize = 240;
const HEIGHT: usize = 150;
const RADIUS: usize = 15;

// Each pass transposes its result so both axes use the same sliding window.
// Repeat boundary pixels instead of adding a dark line at the edges.
fn blur_rows(input: &[Rgb8Pixel], width: usize, output: &mut [Rgb8Pixel]) {
    const DIAMETER: u16 = (2 * RADIUS + 1) as u16;
    let height = input.len() / width;
    for (y, row) in input.chunks_exact(width).enumerate() {
        let first = row[0];
        let mut sum = [first.r, first.g, first.b].map(|v| v as u16 * RADIUS as u16);
        for p in &row[..=RADIUS] {
            sum[0] += p.r as u16;
            sum[1] += p.g as u16;
            sum[2] += p.b as u16;
        }
        for x in 0..width {
            let [r, g, b] = sum.map(|v| ((v + DIAMETER / 2) / DIAMETER) as u8);
            output[x * height + y] = Rgb8Pixel::new(r, g, b);
            let add = row[(x + RADIUS + 1).min(width - 1)];
            let sub = row[x.saturating_sub(RADIUS)];
            sum[0] = sum[0] + add.r as u16 - sub.r as u16;
            sum[1] = sum[1] + add.g as u16 - sub.g as u16;
            sum[2] = sum[2] + add.b as u16 - sub.b as u16;
        }
    }
}

#[derive(Default)]
pub struct Backdrop {
    visible: bool,
    deferred: Option<Frame>,
    scratch: Vec<Rgb8Pixel>,
}

impl Backdrop {
    pub fn clear_picture(&mut self) {
        self.deferred = None;
    }

    pub fn set_visible(&mut self, visible: bool) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
        self.visible = visible;
        if visible {
            // A resize can expose the margins while playback is paused.
            let frame = self.deferred.take()?;
            Some(blurred(&frame, &mut self.scratch))
        } else {
            None
        }
    }

    pub fn for_frame(&mut self, frame: &Frame) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
        if self.visible {
            Some(blurred(frame, &mut self.scratch))
        } else {
            // SharedPixelBuffer::clone retains only a reference to the current picture.
            self.deferred = Some(frame.clone());
            None
        }
    }
}

pub fn blurred(frame: &Frame, scratch: &mut Vec<Rgb8Pixel>) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut image = SharedPixelBuffer::new(WIDTH as u32, HEIGHT as u32);
    let (w, h) = (frame.width() as usize, frame.height() as usize);
    if w == 0 || h == 0 {
        return image;
    }
    let pixels = image.make_mut_slice();
    let dim = |v: u8| (v as u16 * 3 / 5) as u8;
    for (y, row) in pixels.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
        let start = ((2 * y + 1) * h / (HEIGHT * 2)) * w;
        for (x, dst) in row.iter_mut().enumerate() {
            let p = frame.as_slice()[start + (2 * x + 1) * w / (WIDTH * 2)];
            *dst = Rgb8Pixel::new(dim(p.r), dim(p.g), dim(p.b));
        }
    }
    scratch.resize(pixels.len(), Rgb8Pixel::default());
    for _ in 0..2 {
        blur_rows(pixels, WIDTH, scratch);
        blur_rows(scratch, HEIGHT, pixels);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Rgba8Pixel;

    #[test]
    fn hidden_margins_defer_only_the_last_frame_until_a_paused_resize() {
        let mut backdrop = Backdrop::default();
        let mut frame = Frame::new(32, 18);
        for r in [80, 160, 240] {
            frame.make_mut_slice().fill(Rgba8Pixel::new(r, 0, 0, 255));
            assert!(backdrop.for_frame(&frame).is_none());
            assert!(backdrop.scratch.is_empty());
        }
        let current = backdrop.set_visible(true).unwrap();
        assert_eq!(current.as_slice()[0], Rgb8Pixel::new(144, 0, 0));
        assert!(backdrop.set_visible(true).is_none());
        let buffer = backdrop.scratch.as_ptr();
        assert!(backdrop.for_frame(&frame).is_some());
        assert_eq!(buffer, backdrop.scratch.as_ptr());
        backdrop.set_visible(false);
        assert!(backdrop.for_frame(&frame).is_none());
        backdrop.clear_picture();
        assert!(backdrop.set_visible(true).is_none());
    }

    #[test]
    fn background_softens_edges_and_does_not_modify_the_picture() {
        let mut frame = Frame::new(480, 270);
        for row in frame.make_mut_slice().as_chunks_mut::<480>().0 {
            row[..240].fill(Rgba8Pixel::new(255, 0, 0, 255));
            row[240..].fill(Rgba8Pixel::new(0, 0, 255, 255));
        }
        let original = frame.as_bytes().to_vec();
        let image = blurred(&frame, &mut Vec::new());
        assert_eq!(frame.as_bytes(), original);
        let row = &image.as_slice()[..WIDTH];
        assert!(row[0].r > 100 && row[0].r < 255 && row[0].b == 0);
        assert!(row[WIDTH / 2].r > 40 && row[WIDTH / 2].b > 40);
        assert!(row[WIDTH - 1].b > 100 && row[WIDTH - 1].r == 0);
        assert!(row.windows(2).all(|p| p[0].r.abs_diff(p[1].r) < 10));
    }

    #[test]
    fn consecutive_frames_and_extreme_aspects_are_independent() {
        for (w, h, red) in [(1, 1, true), (1, 8192, false), (8192, 1, true)] {
            let mut frame = Frame::new(w, h);
            frame.make_mut_slice().fill(if red {
                Rgba8Pixel::new(255, 0, 0, 255)
            } else {
                Rgba8Pixel::new(0, 255, 0, 255)
            });
            let image = blurred(&frame, &mut Vec::new());
            assert_eq!(image.as_slice().len(), WIDTH * HEIGHT);
            assert!(image.as_slice().iter().all(|p| if red {
                p.r > 0 && p.g == 0
            } else {
                p.r == 0 && p.g > 0
            }));
        }
    }
}
