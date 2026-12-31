//! Fallback for LibVLC's packed BGRX output. The source pitch can include
//! padding. The fourth byte is unused and must never affect output opacity.
use super::{Frame, Plane};

// Only the first frame can already have been delivered before the consumer
// learns the visible track size. A channel-independent resize commutes
// with R/B exchange, so undo the packed converter's final swizzle.
pub(super) fn resize_rgba(src: &Frame, width: u32, height: u32) -> Frame {
    let mut dst = Frame::new(width, height);
    let plane = Plane {
        width: src.width() as usize,
        height: src.height() as usize,
        pitch: src.width() as usize * 4,
        offset: 0,
    };
    Scaler::default().rgb(src.as_bytes(), plane, &mut dst);
    for pixel in dst.make_mut_bytes().as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    dst
}

#[derive(Default)]
pub(super) struct Scaler {
    #[cfg(not(target_os = "macos"))]
    filter: Lanczos,
    previous: Vec<u8>,
}

impl Scaler {
    pub(super) fn rgb(&mut self, src: &[u8], plane: Plane, dst: &mut Frame) {
        #[cfg(target_os = "macos")]
        {
            if super::planar::scale_packed(src, plane, dst) {
                for pixel in dst.make_mut_bytes().as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                    pixel[3] = 255;
                }
                return;
            }
            // Accelerate can reject a temporary allocation. Never publish
            // an uninitialized or stale frame on failure.
            Lanczos::default().render(src, plane, dst);
        }
        #[cfg(not(target_os = "macos"))]
        self.filter.render(src, plane, dst);
    }

    pub(super) fn sharpen(&mut self, frame: &mut Frame) {
        let pitch = frame.width() as usize * 4;
        let pixels = frame.make_mut_bytes();
        if pitch < 12 || pixels.len() < 3 * pitch {
            return;
        }
        self.previous.clear();
        self.previous.extend_from_slice(&pixels[..pitch]);
        for y in (pitch..pixels.len() - pitch).step_by(pitch) {
            let (row, next) = pixels[y..].split_at_mut(pitch);
            let mut left = [row[0], row[1], row[2]];
            for x in (4..pitch - 4).step_by(4) {
                for (i, l) in left.iter_mut().enumerate() {
                    let k = x + i;
                    let value = row[k];
                    let edge = 4 * value as i16
                        - *l as i16
                        - row[k + 4] as i16
                        - self.previous[k] as i16
                        - next[k] as i16;
                    self.previous[k] = value;
                    *l = value;
                    row[k] = (value as i16 + (edge / 12).clamp(-16, 16)).clamp(0, 255) as u8;
                }
            }
        }
    }
}

// Cache the two separable Lanczos-3 kernels for the negotiated size.
// Widen the footprint during decimation to filter out high frequencies.
#[derive(Default)]
struct Axis {
    spans: Vec<(usize, usize, usize)>,
    weights: Vec<f32>,
}
impl Axis {
    fn new(input: usize, output: usize) -> Self {
        let mut axis = Self::default();
        let ratio = input as f64 / output as f64;
        let scale = ratio.max(1.);
        for i in 0..output {
            let center = (i as f64 + 0.5) * ratio - 0.5;
            let start = (center - 3. * scale).ceil() as usize;
            let end = ((center + 3. * scale).floor() as usize + 1).min(input);
            let base = axis.weights.len();
            for j in start..end {
                let t = std::f64::consts::PI * (j as f64 - center) / scale;
                let weight = if t.abs() < 1e-8 {
                    1.
                } else {
                    3. * t.sin() * (t / 3.).sin() / (t * t)
                };
                axis.weights.push(weight as f32);
            }
            let sum = axis.weights[base..].iter().sum::<f32>();
            for v in &mut axis.weights[base..] {
                *v /= sum;
            }
            axis.spans.push((start, end, base));
        }
        axis
    }
    fn taps(&self, index: usize) -> (usize, &[f32]) {
        let (start, end, base) = self.spans[index];
        (start, &self.weights[base..base + end - start])
    }
}

#[derive(Default)]
struct Lanczos {
    size: (usize, usize, usize, usize),
    x: Axis,
    y: Axis,
    rows: Vec<Vec<[f32; 4]>>,
    sum: Vec<[f32; 4]>,
}

impl Lanczos {
    fn render(&mut self, data: &[u8], plane: Plane, frame: &mut Frame) {
        let (w, h) = (frame.width() as usize, frame.height() as usize);
        let size = (plane.width, plane.height, w, h);
        if self.size != size {
            self.size = size;
            self.x = Axis::new(plane.width, w);
            self.y = Axis::new(plane.height, h);
            let capacity = self
                .y
                .spans
                .iter()
                .map(|(a, b, _)| b - a)
                .max()
                .unwrap_or(1);
            self.rows = vec![vec![[0.; 4]; w]; capacity];
            self.sum = vec![[0.; 4]; w];
        }
        // Only retain rows needed by the vertical kernel. Each source row
        // is filtered horizontally at most once per frame.
        let mut computed = 0;
        let capacity = self.rows.len();
        for (y, out) in frame.make_mut_bytes().chunks_exact_mut(w * 4).enumerate() {
            let (top, weights) = self.y.taps(y);
            self.sum.fill([0.; 4]);
            for (dy, &weight) in weights.iter().enumerate() {
                let n = top + dy;
                let row = &mut self.rows[n % capacity];
                if n >= computed {
                    let src = &data[n * plane.pitch..][..plane.width * 4]
                        .as_chunks::<4>()
                        .0;
                    for (x, pixel) in row.iter_mut().enumerate() {
                        let (left, kernel) = self.x.taps(x);
                        *pixel = [0.; 4];
                        for (s, &k) in src[left..].iter().zip(kernel) {
                            for c in 0..3 {
                                pixel[c] += s[c] as f32 * k;
                            }
                        }
                    }
                    computed = n + 1;
                }
                for (d, s) in self.sum.iter_mut().zip(row) {
                    for c in 0..3 {
                        d[c] += s[c] * weight;
                    }
                }
            }
            for (d, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(&self.sum) {
                *d = [
                    (s[2] + 0.5) as u8,
                    (s[1] + 0.5) as u8,
                    (s[0] + 0.5) as u8,
                    255,
                ];
            }
        }
    }
}

#[cfg(test)]
#[test]
fn quality_lanczos_handles_padding_edges_and_reusing_rows() {
    let plane = Plane {
        width: 3,
        height: 9,
        pitch: 32,
        offset: 0,
    };
    let mut scaler = Scaler::default();
    let mut filter = Lanczos::default();
    for (w, h) in [(12, 36), (2, 6), (2, 6), (8, 24)] {
        let mut bytes = [0; 32 * 9];
        for row in bytes.as_chunks_mut::<32>().0 {
            for pix in row[..12].as_chunks_mut::<4>().0 {
                pix.copy_from_slice(&[21, 80, 219, 0]);
            }
        }
        let mut frame = Frame::new(w, h);
        scaler.rgb(&bytes, plane, &mut frame);
        scaler.sharpen(&mut frame);
        assert!(
            frame
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .all(|p| p == [219, 80, 21, 255])
        );
        filter.render(&bytes, plane, &mut frame);
        assert!(
            frame
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .all(|p| p == [219, 80, 21, 255])
        );
        bytes.fill(0);
        filter.render(&bytes, plane, &mut frame);
        assert!(
            frame
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .all(|p| p == [0, 0, 0, 255])
        );
    }
}

#[cfg(test)]
#[test]
fn quality_sharpen_preserves_flat_areas_and_opacity() {
    let mut frame = Frame::new(8, 6);
    for row in frame.make_mut_bytes().as_chunks_mut::<32>().0 {
        for (index, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let channel = if index < 4 { 64 } else { 192 };
            *pixel = [channel, channel, channel, 255];
        }
    }
    Scaler::default().sharpen(&mut frame);
    let row = &frame.as_slice()[16..24];
    assert_eq!((row[2].r, row[5].r), (64, 192));
    assert!(row[3].r < 64 && row[4].r > 192);
    assert!(frame.as_slice().iter().all(|pixel| pixel.a == 255));
}
