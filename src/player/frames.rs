//! One vmem surface per format negotiation. LibVLC owns it from setup to
//! cleanup. The Slint event thread only receives completed frames.
#[cfg(target_os = "macos")]
mod planar;
mod scale;
use super::vlc_ffi::Opaque;
#[cfg(target_os = "macos")]
use crate::scanner::media_tools::ColorMatrix;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    ffi::c_char,
    ptr,
    sync::{Arc, Mutex},
};

pub type Frame = SharedPixelBuffer<Rgba8Pixel>;
type Wake = Arc<dyn Fn() + Send + Sync>;
#[cfg(target_os = "macos")]
pub(super) type Matrix = Arc<std::sync::OnceLock<ColorMatrix>>;

#[derive(Default)]
struct Slot {
    latest: Option<Frame>,
    wake: Option<Wake>,
    in_flight: bool,
    paused: bool,
    compact: bool,
    viewport: Option<(u32, u32)>,
    surface: Option<(u32, u32)>,
    track: Option<(u32, u32)>,
    quality: i32,
    sharpen: bool,
    pip: Option<(u32, u32)>,
    #[cfg(target_os = "macos")]
    matrix: Matrix,
    generation: u64,
}

#[derive(Clone, Default)]
pub(super) struct Mailbox(Arc<Mutex<Slot>>);

// Keep at most one frame in the event loop and the newest one in the mailbox.
// The UI releases this guard even when its window has already disappeared.
pub struct Delivery {
    mailbox: Mailbox,
    generation: u64,
}

impl Mailbox {
    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_wake(&self, wake: Wake) {
        self.slot().wake = Some(wake);
    }

    pub(super) fn set_paused(&self, paused: bool) {
        let mut slot = self.slot();
        // The seek-strip sampler explicitly asks for a picture even if its
        // pixels are identical to the last one. Only filter UI repaints.
        slot.paused = paused && slot.wake.is_some();
    }

    pub(super) fn set_compact(&self, compact: bool) {
        self.slot().compact = compact;
    }

    pub(super) fn set_pip(&self, pixels: Option<(u32, u32)>) {
        self.slot().pip = pixels;
    }

    #[cfg(target_os = "macos")]
    pub(super) fn set_probe(&self, matrix: Matrix) {
        self.slot().matrix = matrix;
    }

    pub(super) fn set_track_size(&self, w: u32, h: u32, frame: Frame) -> Frame {
        let mut slot = self.slot();
        let Some((sw, sh)) = slot.surface else {
            return frame;
        };
        // Only compensate codec alignment. Keep VLC's orientation on rotated
        // tracks and ignore metadata from an unrelated or differently sized stream.
        if (w, h) == (sw, sh)
            || w > sw
            || h > sh
            || sw - w >= 64
            || sh - h >= 64
            || !w.is_multiple_of(2)
            || !h.is_multiple_of(2)
            || (w > h) != (sw > sh)
        {
            return frame;
        }
        slot.track = Some((w, h));
        let (width, height, _) = slot.target(w, h);
        drop(slot);
        if (width, height) == (frame.width(), frame.height()) {
            return frame;
        }
        scale::resize_rgba(&frame, width, height)
    }

    pub(super) fn set_quality(&self, quality: i32, sharpen: bool) {
        let mut slot = self.slot();
        slot.quality = quality;
        slot.sharpen = sharpen;
    }

    pub(super) fn set_viewport(&self, viewport: Option<(u32, u32)>) -> bool {
        let mut slot = self.slot();
        let changed = slot.viewport != viewport;
        slot.viewport = viewport;
        changed && slot.quality == 0 && !slot.compact && slot.pip.is_none()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn dimensions(&self, w: u32, h: u32, preview: bool) -> (u32, u32, bool) {
        if preview {
            let (w, h) = output_size(w, h, false, Some((320, 320)));
            return (w, h, false);
        }
        self.slot().target(w, h)
    }

    pub(super) fn publish(&self, frame: Frame) {
        let mut slot = self.slot();
        let previous = slot.latest.replace(frame);
        if previous.is_none()
            && !slot.in_flight
            && let Some(wake) = slot.wake.clone()
        {
            drop(slot);
            wake();
        }
    }

    pub(super) fn take(&self) -> Option<Frame> {
        self.slot().latest.take()
    }

    pub(super) fn take_for_ui(&self) -> Option<(Frame, Delivery)> {
        let mut slot = self.slot();
        if slot.in_flight {
            return None;
        }
        let frame = slot.latest.take()?;
        slot.in_flight = true;
        Some((
            frame,
            Delivery {
                mailbox: self.clone(),
                generation: slot.generation,
            },
        ))
    }

    pub(super) fn reset(&self) {
        let mut slot = self.slot();
        slot.latest = None;
        slot.in_flight = false;
        slot.paused = false;
        slot.track = None;
        slot.surface = None;
        #[cfg(target_os = "macos")]
        {
            slot.matrix = Matrix::default();
        }
        slot.generation = slot.generation.wrapping_add(1);
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let mut slot = self.mailbox.slot();
        if slot.generation != self.generation {
            return;
        }
        slot.in_flight = false;
        // A picture may have arrived during presentation, even the final
        // one after a paused seek. Don't wait for another VLC callback.
        if slot.latest.is_some()
            && let Some(wake) = slot.wake.clone()
        {
            drop(slot);
            wake();
        }
    }
}

#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Block([u8; 32]);

#[derive(Clone, Copy, Default)]
struct Plane {
    offset: usize,
    pitch: usize,
    width: usize,
    height: usize,
}

struct Surface {
    output: Mailbox,
    width: u32,
    height: u32,
    planes: [Plane; 3],
    #[cfg(target_os = "macos")]
    planar: Option<planar::Planar>,
    data: Vec<Block>,
    paused_pixels: Vec<u8>,
    sharpened: bool,
    scaler: scale::Scaler,
    buffers: [Option<Frame>; 2],
}

pub(super) fn valid_size(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= 8192 && h <= 8192 && u64::from(w) * u64::from(h) <= 16_777_216
}

pub(super) fn preview_size(w: u32, h: u32) -> (u32, u32) {
    let edge = w.max(h).max(320);
    ((w * 320 / edge).max(2) & !1, (h * 320 / edge).max(2) & !1)
}

// All callbacks run on VLC threads. No calls into Slint's window or LibVLC
// are made from here. The original opaque points to a boxed Mailbox.
// Ask VLC's video output to scale before copying into the UI mailbox.
pub unsafe extern "C" fn setup_preview(
    opaque: *mut Opaque,
    chroma: *mut c_char,
    width: *mut u32,
    height: *mut u32,
    pitches: *mut u32,
    lines: *mut u32,
) -> u32 {
    unsafe {
        let (w, h) = (*width, *height);
        if !valid_size(w, h) {
            return 0;
        }
        (*width, *height) = preview_size(w, h);
        setup(opaque, chroma, width, height, pitches, lines)
    }
}

pub unsafe extern "C" fn setup(
    opaque: *mut Opaque,
    chroma: *mut c_char,
    width: *mut u32,
    height: *mut u32,
    pitches: *mut u32,
    lines: *mut u32,
) -> u32 {
    let (w, h) = unsafe { (*width, *height) };
    if !valid_size(w, h) {
        return 0;
    }
    // SAFETY: VLC supplies a live Mailbox and pitch/line arrays with
    // space for the negotiated planes. Only use planar for even sizes.
    let output = unsafe { (&*(*opaque).cast::<Mailbox>()).clone() };
    {
        let mut slot = output.slot();
        if slot.surface != Some((w, h)) {
            slot.track = None;
            slot.surface = Some((w, h));
        }
    }
    #[cfg(target_os = "macos")]
    let planar = output
        .slot()
        .matrix
        .get()
        .copied()
        .filter(|_| w % 2 == 0 && h % 2 == 0)
        .and_then(planar::Planar::new);
    #[cfg(target_os = "macos")]
    let yuv = planar.is_some();
    #[cfg(not(target_os = "macos"))]
    let yuv = false;
    let mut planes = [Plane::default(); 3];
    let mut len = 0;
    for (i, plane) in planes.iter_mut().take(if yuv { 3 } else { 1 }).enumerate() {
        let (width, height) = if i == 0 { (w, h) } else { (w / 2, h / 2) };
        let pitch = (width * if yuv { 1 } else { 4 }).next_multiple_of(32);
        let rows = height.next_multiple_of(32);
        *plane = Plane {
            offset: len,
            pitch: pitch as usize,
            width: width as usize,
            height: height as usize,
        };
        len += pitch as usize * rows as usize;
        unsafe {
            *pitches.add(i) = pitch;
            *lines.add(i) = rows;
        }
    }
    let mut data = Vec::new();
    if data.try_reserve_exact(len / 32).is_err() {
        return 0;
    }
    data.resize(len / 32, Block([0; 32]));
    unsafe {
        let code = if yuv { b"I420" } else { b"RV32" };
        ptr::copy_nonoverlapping(code.as_ptr(), chroma.cast(), 4);
        *opaque = Box::into_raw(Box::new(Surface {
            output,
            width: w,
            height: h,
            planes,
            data,
            #[cfg(target_os = "macos")]
            planar,
            paused_pixels: Vec::new(),
            sharpened: false,
            scaler: scale::Scaler::default(),
            buffers: [None, None],
        }))
        .cast();
    }
    1
}

pub unsafe extern "C" fn lock(opaque: Opaque, planes: *mut Opaque) -> Opaque {
    // vmem uses one picture at a time for this negotiated output. The memory
    // remains allocated between lock and display and is 32-byte aligned.
    unsafe {
        let surface = &mut *opaque.cast::<Surface>();
        let base = surface.data.as_mut_ptr().cast::<u8>();
        for (i, plane) in surface.planes.iter().enumerate() {
            if plane.pitch != 0 {
                *planes.add(i) = base.add(plane.offset).cast();
            }
        }
    }
    opaque
}

impl Slot {
    fn target(&self, w: u32, h: u32) -> (u32, u32, bool) {
        let (width, height) = if self.compact || self.pip.is_some() {
            // Temporary surfaces never upscale. Restore the user's choice on return.
            output_size(w, h, self.compact, self.pip)
        } else if self.quality == 0 {
            output_size(w, h, false, self.viewport)
        } else if let Some(&(long, short)) = self.quality.checked_sub(2).and_then(|i| {
            [
                (3840, 2160),
                (2560, 1440),
                (1920, 1080),
                (1280, 720),
                (854, 480),
                (640, 360),
            ]
            .get(i as usize)
        }) {
            let (width, height) = if w >= h { (long, short) } else { (short, long) };
            fit(w, h, width, height)
        } else {
            (w, h)
        };
        (width, height, self.sharpen)
    }
}

// PiP uses the physical content area of its own window. The embedded
// card never exceeds 400 x 225 logical pixels, allowing for a 2x display.
fn output_size(w: u32, h: u32, compact: bool, pip: Option<(u32, u32)>) -> (u32, u32) {
    let Some((width, height)) = pip.or_else(|| compact.then_some((800, 450))) else {
        return (w, h);
    };
    if (w <= width && h <= height) || w < 2 || h < 2 {
        return (w, h);
    }
    fit(w, h, width.clamp(2, w) & !1, height.clamp(2, h) & !1)
}

// Fit inside the chosen box. Round to the closest even size for I420.
// Inputs are bounded by valid_size() and the largest preset (3840×2160).
fn fit(w: u32, h: u32, width: u32, height: u32) -> (u32, u32) {
    if w * height >= h * width {
        (width, ((h * width + w) / w).max(2) & !1)
    } else {
        (((w * height + h) / h).max(2) & !1, height)
    }
}

fn rgb(bytes: &[u8], plane: Plane, frame: &mut Frame) {
    let w = frame.width() as usize;
    // RV32 on little-endian Windows and macOS is BGRX.
    for (out, row) in frame
        .make_mut_bytes()
        .chunks_exact_mut(w * 4)
        .zip(bytes.chunks_exact(plane.pitch))
    {
        for (d, s) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<4>().0)
        {
            *d = [s[2], s[1], s[0], 255];
        }
    }
}

pub unsafe extern "C" fn display(opaque: Opaque, _picture: Opaque) {
    // VLC has finished writing this surface. No Slint or VLC calls while
    // the mailbox is locked. A seek or subtitles can change a paused image.
    let surface = unsafe { &mut *opaque.cast::<Surface>() };
    let (paused, (w, h, sharpen)) = {
        let slot = surface.output.slot();
        let (width, height) = slot.track.unwrap_or((surface.width, surface.height));
        (slot.paused, slot.target(width, height))
    };
    let bytes = unsafe {
        std::slice::from_raw_parts(surface.data.as_ptr().cast::<u8>(), surface.data.len() * 32)
    };
    let same_size = |frame: &Frame| frame.width() == w && frame.height() == h;
    if paused {
        if surface.buffers[0].as_ref().is_some_and(same_size)
            && surface.sharpened == sharpen
            && surface.paused_pixels == bytes
        {
            return;
        }
        surface.paused_pixels.clear();
        surface.paused_pixels.extend_from_slice(bytes);
    } else if !surface.paused_pixels.is_empty() {
        surface.paused_pixels = Vec::new();
    }

    // Retain two output buffers, releasing the previous resolution as
    // soon as it ceases to be displayed.
    let [front, back] = &mut surface.buffers;
    if !back.as_ref().is_some_and(same_size) {
        *back = Some(Frame::new(w, h));
    }
    let Some(frame) = back else { return };
    #[cfg(target_os = "macos")]
    let rendered = if let Some(planar) = &mut surface.planar {
        if !planar.render(bytes, &surface.planes, frame) {
            surface.paused_pixels.clear();
            return;
        }
        true
    } else {
        false
    };
    #[cfg(not(target_os = "macos"))]
    let rendered = false;
    if !rendered {
        if (w, h) == (surface.width, surface.height) {
            rgb(bytes, surface.planes[0], frame);
        } else {
            surface.scaler.rgb(bytes, surface.planes[0], frame);
        }
    }
    surface.sharpened = sharpen;
    if sharpen {
        surface.scaler.sharpen(frame);
    }
    if paused
        && front
            .as_ref()
            .is_some_and(|last| same_size(last) && last.as_bytes() == frame.as_bytes())
    {
        return;
    }
    surface.output.publish(frame.clone());
    if !front.as_ref().is_some_and(same_size) {
        *front = None;
    }
    surface.buffers.swap(0, 1);
}
pub unsafe extern "C" fn cleanup(opaque: Opaque) {
    unsafe {
        drop(Box::from_raw(opaque.cast::<Surface>()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn frame_ready_coalesces_bursts_and_wakes_after_a_slow_ui() {
        let mailbox = Mailbox::default();
        let (tx, rx) = mpsc::channel();
        mailbox.set_wake(Arc::new(move || tx.send(()).unwrap()));
        for width in 1..=5 {
            mailbox.publish(Frame::new(width, 1));
        }
        assert_eq!(rx.try_iter().count(), 1);
        let (frame, guard) = mailbox.take_for_ui().unwrap();
        assert_eq!(frame.width(), 5);
        mailbox.publish(Frame::new(6, 1));
        mailbox.publish(Frame::new(7, 1));
        assert!(mailbox.take_for_ui().is_none());
        assert!(rx.try_recv().is_err());
        drop(guard);
        assert_eq!(rx.try_iter().count(), 1);
        assert_eq!(mailbox.take_for_ui().unwrap().0.width(), 7);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn frame_ready_from_previous_media_cannot_unlock_a_replay() {
        let mailbox = Mailbox::default();
        mailbox.publish(Frame::new(1, 1));
        let (_, previous) = mailbox.take_for_ui().unwrap();
        mailbox.publish(Frame::new(2, 1));
        mailbox.reset();
        assert!(mailbox.take_for_ui().is_none());
        mailbox.publish(Frame::new(3, 1));
        let (_, current) = mailbox.take_for_ui().unwrap();
        drop(previous);
        mailbox.publish(Frame::new(4, 1));
        assert!(mailbox.take_for_ui().is_none());
        drop(current);
        assert_eq!(mailbox.take_for_ui().unwrap().0.width(), 4);
    }

    #[test]
    fn quality_compensates_only_vlc_alignment_and_forgets_it_on_reset() {
        let mailbox = Mailbox::default();
        mailbox.slot().surface = Some((640, 384));
        let mut frame = Frame::new(640, 384);
        frame
            .make_mut_bytes()
            .as_chunks_mut::<4>()
            .0
            .fill([235, 45, 7, 255]);
        let raw = mailbox.set_track_size(360, 640, frame);
        assert!(mailbox.slot().track.is_none());
        let fixed = mailbox.set_track_size(640, 360, raw);
        assert_eq!((fixed.width(), fixed.height()), (640, 360));
        assert_eq!(&fixed.as_bytes()[..4], &[235, 45, 7, 255]);
        assert_eq!(mailbox.slot().track, Some((640, 360)));
        mailbox.reset();
        assert!(mailbox.slot().track.is_none());
    }

    #[test]
    fn quality_preserves_geometry_and_restores_after_temporary_surfaces() {
        let mut slot = Slot {
            viewport: Some((2200, 1000)),
            ..Default::default()
        };
        assert_eq!(slot.target(3840, 2160), (1778, 1000, false));
        assert_eq!(slot.target(640, 360), (640, 360, false));
        slot.quality = 1;
        assert_eq!(slot.target(3840, 2160), (3840, 2160, false));
        slot.sharpen = true;
        for (i, (w, h)) in [
            (3840, 2160),
            (2560, 1440),
            (1920, 1080),
            (1280, 720),
            (854, 480),
            (640, 360),
        ]
        .into_iter()
        .enumerate()
        {
            slot.quality = i as i32 + 2;
            assert_eq!(slot.target(640, 360), (w, h, true));
            assert_eq!(slot.target(2160, 3840), (h, w, true));
        }
        slot.quality = 2;
        assert_eq!(slot.target(640, 480), (2880, 2160, true));
        slot.compact = true;
        assert_eq!(slot.target(1920, 1080), (800, 450, true));
        slot.pip = Some((320, 180));
        assert_eq!(slot.target(1920, 1080), (320, 180, true));
        slot.compact = false;
        slot.pip = None;
        assert_eq!(slot.target(1920, 1080), (3840, 2160, true));
    }

    #[test]
    fn compact_output_fits_retina_card_without_upscaling() {
        for (src, expected) in [
            ((3840, 2160), (800, 450)),
            ((1920, 1080), (800, 450)),
            ((1080, 1920), (254, 450)),
            ((1920, 800), (800, 334)),
            ((320, 180), (320, 180)),
        ] {
            assert_eq!(output_size(src.0, src.1, true, None), expected);
            assert_eq!(output_size(src.0, src.1, false, None), src);
        }
    }

    #[test]
    fn compact_output_fits_pip_pixels_without_cropping_or_upscaling() {
        for (src, pixels, expected) in [
            ((3840, 2160), (640, 360), (640, 360)),
            ((3840, 2160), (1280, 720), (1280, 720)),
            ((1920, 1080), (961, 541), (960, 540)),
            ((1080, 1920), (1280, 720), (406, 720)),
            ((3840, 1600), (1280, 720), (1280, 534)),
            ((640, 480), (1280, 720), (640, 480)),
            ((640, 480), (u32::MAX, 360), (480, 360)),
        ] {
            assert_eq!(output_size(src.0, src.1, false, Some(pixels)), expected);
            // A delayed card transition cannot override an active PiP.
            assert_eq!(output_size(src.0, src.1, true, Some(pixels)), expected);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn compact_output_preserves_planar_color_seek_and_paused_restore() {
        let mut mailbox = Mailbox::default();
        mailbox.set_wake(Arc::new(|| {}));
        assert!(mailbox.slot().matrix.set(ColorMatrix::Bt709).is_ok());
        let mut opaque = ptr::from_mut(&mut mailbox).cast();
        let mut chroma = [0u8; 4];
        let (mut width, mut height) = (960, 540);
        let mut pitch = [0u32; 3];
        let mut lines = [0u32; 3];
        let mut planes = [ptr::null_mut(); 3];
        // Red, video range BT.709. A luma-only seek must be delivered on
        // pause; the next identical refresh must not wake the library.
        unsafe {
            assert_eq!(
                setup(
                    &mut opaque,
                    chroma.as_mut_ptr().cast(),
                    &mut width,
                    &mut height,
                    pitch.as_mut_ptr(),
                    lines.as_mut_ptr()
                ),
                1
            );
            assert_eq!(&chroma, b"I420");
            let picture = lock(opaque, planes.as_mut_ptr());
            for (i, value) in [63, 102, 240].into_iter().enumerate() {
                assert_eq!(planes[i].addr() % 32, 0);
                assert!(pitch[i] >= if i == 0 { width } else { width / 2 });
                ptr::write_bytes(
                    planes[i].cast::<u8>(),
                    value,
                    (pitch[i] * lines[i]) as usize,
                );
            }
            display(opaque, picture);
            let first = mailbox.take().unwrap();
            let color = &first.as_bytes()[..4];
            assert!(color[0] >= 253 && color[1] <= 2 && color[2] <= 2 && color[3] == 255);
            mailbox.set_paused(true);
            mailbox.set_compact(true);
            display(opaque, picture);
            let card = mailbox.take().unwrap();
            assert_eq!((card.width(), card.height()), (800, 450));
            display(opaque, picture);
            assert!(mailbox.take().is_none());
            *planes[0].cast::<u8>().add(100 * pitch[0] as usize + 100) = 235;
            display(opaque, picture);
            assert!(mailbox.take().is_some());
            mailbox.set_compact(false);
            mailbox.set_pip(Some((640, 480)));
            display(opaque, picture);
            let pip = mailbox.take().unwrap();
            assert_eq!((pip.width(), pip.height()), (640, 360));
            display(opaque, picture);
            assert!(mailbox.take().is_none());
            mailbox.set_pip(None);
            display(opaque, picture);
            let full = mailbox.take().unwrap();
            assert_eq!((full.width(), full.height()), (960, 540));
            assert_ne!(first.as_bytes(), full.as_bytes());
            cleanup(opaque);
        }
    }

    #[test]
    fn padded_bgrx_frame_is_opaque_and_oversized_formats_are_rejected() {
        let mut mailbox = Mailbox::default();
        let mut opaque = ptr::from_mut(&mut mailbox).cast();
        let mut chroma = [0; 4];
        let (mut w, mut h, mut pitch, mut lines) = (u32::MAX, 2, 0, 0);
        unsafe {
            assert_eq!(
                setup(
                    &mut opaque,
                    chroma.as_mut_ptr(),
                    &mut w,
                    &mut h,
                    &mut pitch,
                    &mut lines
                ),
                0
            );
            w = 3;
            assert_eq!(
                setup(
                    &mut opaque,
                    chroma.as_mut_ptr(),
                    &mut w,
                    &mut h,
                    &mut pitch,
                    &mut lines
                ),
                1
            );
            let mut plane = ptr::null_mut();
            let picture = lock(opaque, &mut plane);
            assert_eq!(plane.addr() % 32, 0);
            ptr::copy_nonoverlapping(
                [3u8, 4, 5, 0].as_ptr(),
                plane.cast::<u8>().add(pitch as usize),
                4,
            );
            display(opaque, picture);
            let first = mailbox.take().unwrap();
            mailbox.set_wake(Arc::new(|| {}));
            mailbox.set_paused(true);
            let picture = lock(opaque, &mut plane);
            display(opaque, picture);
            assert!(mailbox.take_for_ui().is_none());
            for n in 1..=3 {
                let picture = lock(opaque, &mut plane);
                *plane.cast::<u8>().add(pitch as usize) = n;
                display(opaque, picture);
                let current = mailbox.take().unwrap();
                assert_eq!(&current.as_bytes()[12..16], &[5, 4, n, 255]);
            }
            mailbox.set_paused(false);
            let picture = lock(opaque, &mut plane);
            display(opaque, picture);
            assert!(mailbox.take_for_ui().is_some());
            // The ring wrapped while the renderer kept its first image.
            cleanup(opaque);
            assert_eq!(&first.as_bytes()[12..16], &[5, 4, 3, 255]);
        }
    }
}
