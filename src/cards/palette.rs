//! Derive a stable highlight from an already decoded cover or first frame.
use crate::CardPalette;
use slint::{Color, SharedPixelBuffer};

const COLS: usize = 32;
const ROWS: usize = 18;
const BINS: usize = 24;
const STEP: f32 = 360. / BINS as f32;

pub(super) fn sample<P: Clone>(
    image: &SharedPixelBuffer<P>,
    rgb: impl Fn(&P) -> [u8; 3],
) -> CardPalette {
    let (w, h) = (image.width() as usize, image.height() as usize);
    if w == 0 || h == 0 {
        return CardPalette::default();
    }

    // Sample the central 16:9 crop shown by image-fit: cover. The cost is
    // bounded even for tall JPEGs. Black bars and grey pixels carry no vote.
    let cw = w.min((h * COLS / ROWS).max(1));
    let ch = h.min((w * ROWS / COLS).max(1));
    let mut votes = [0u32; BINS];
    for row in 0..ROWS {
        let y = (h - ch) / 2 + (2 * row + 1) * ch / (2 * ROWS);
        for col in 0..COLS {
            let x = (w - cw) / 2 + (2 * col + 1) * cw / (2 * COLS);
            let [r, g, b] = rgb(&image.as_slice()[y * w + x]);
            let chroma = r.max(g).max(b) - r.min(g).min(b);
            if chroma >= 24 {
                let hue = Color::from_rgb_u8(r, g, b).to_hsva().hue;
                let bin = (hue / STEP).round() as usize % BINS;
                votes[bin] += u32::from(chroma);
            }
        }
    }
    // Combine neighbouring hues, including reds on either side of 0°.
    let peak = (0..BINS).max_by_key(|&i| votes[i]).unwrap();
    let left = votes[(peak + BINS - 1) % BINS];
    let right = votes[(peak + 1) % BINS];
    let weight = left + votes[peak] + right;
    let offset = (right as f32 - left as f32) / weight.max(1) as f32;
    let hue = ((peak as f32 + offset) * STEP).rem_euclid(360.);
    // Keep near-monochrome covers neutral, even with a small vivid logo.
    let strength = ((weight as f32 / (COLS * ROWS) as f32 - 6.) / 16.).clamp(0., 1.);
    let tone = |saturation, value| Color::from_hsva(hue, strength * saturation, value / 255., 1.);
    CardPalette {
        surface: tone(0.52, 32. + 9. * strength),
        title: tone(0.13, 250. + 5. * strength),
        detail: tone(0.32, 190. + 49. * strength),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Rgb8Pixel;

    fn palette(image: &SharedPixelBuffer<Rgb8Pixel>) -> CardPalette {
        sample(image, |p| [p.r, p.g, p.b])
    }

    #[test]
    fn card_palette_follows_the_cover_while_keeping_text_legible() {
        for (r, g, b) in [(240, 13, 18), (164, 196, 24), (25, 92, 181)] {
            let mut image = SharedPixelBuffer::new(1, 1);
            image.make_mut_slice()[0] = Rgb8Pixel::new(r, g, b);
            let CardPalette {
                surface,
                title,
                detail,
            } = palette(&image);
            let hue = Color::from_rgb_u8(r, g, b).to_hsva().hue;
            for c in [surface, title, detail] {
                // Bin rounding can make two nearly equal channels identical.
                let delta = (c.to_hsva().hue - hue).abs();
                assert!(delta.min(360. - delta) <= STEP / 2. + 2., "{hue}° -> {c:?}");
            }
            assert!(surface.red().max(surface.green()).max(surface.blue()) < 45);
            assert!(title.red().min(title.green()).min(title.blue()) > 210);
            assert!(detail.red().min(detail.green()).min(detail.blue()) > 150);
        }
    }

    #[test]
    fn card_palette_ignores_outside_crop_and_isolated_colour() {
        let mut image = SharedPixelBuffer::new(32, 200);
        image.make_mut_slice().fill(Rgb8Pixel::new(0, 0, 255));
        let center = &mut image.make_mut_slice()[32 * 91..32 * 109];
        center.fill(Rgb8Pixel::new(100, 102, 98));
        center[..8].fill(Rgb8Pixel::new(255, 0, 0));
        assert_eq!(palette(&image).surface, Color::from_rgb_u8(32, 32, 32));
    }
}
