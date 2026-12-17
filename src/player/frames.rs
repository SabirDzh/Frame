//! One vmem surface per format negotiation. LibVLC owns it from setup to
//! cleanup. The Slint event thread only receives copies of completed frames.
use super::vlc_ffi::Opaque;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    ffi::c_char,
    ptr,
    sync::{Arc, Mutex},
};

pub type Frame = SharedPixelBuffer<Rgba8Pixel>;
pub type Mailbox = Arc<Mutex<Option<Frame>>>;

#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Block([u8; 32]);

struct Surface {
    output: Mailbox,
    width: u32,
    height: u32,
    pitch: usize,
    data: Vec<Block>,
}

fn valid_size(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= 8192 && h <= 8192 && u64::from(w) * u64::from(h) <= 16_777_216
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
        let edge = w.max(h).max(320);
        *width = (w * 320 / edge).max(2) & !1;
        *height = (h * 320 / edge).max(2) & !1;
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
    let pitch = (w * 4).next_multiple_of(32);
    let rows = h.next_multiple_of(32);
    let count = (pitch as usize / 32) * rows as usize;
    let mut data = Vec::new();
    if data.try_reserve_exact(count).is_err() {
        return 0;
    }
    data.resize(count, Block([0; 32]));
    unsafe {
        let output = (&*(*opaque).cast::<Mailbox>()).clone();
        ptr::copy_nonoverlapping(b"RV32".as_ptr(), chroma.cast(), 4);
        *pitches = pitch;
        *lines = rows;
        *opaque = Box::into_raw(Box::new(Surface {
            output,
            width: w,
            height: h,
            pitch: pitch as usize,
            data,
        }))
        .cast();
    }
    1
}

pub unsafe extern "C" fn lock(opaque: Opaque, planes: *mut Opaque) -> Opaque {
    // vmem uses one picture at a time for this negotiated output. The memory
    // remains allocated between lock and display and is 32-byte aligned.
    unsafe {
        *planes = (*opaque.cast::<Surface>()).data.as_mut_ptr().cast();
    }
    opaque
}

pub unsafe extern "C" fn display(opaque: Opaque, _picture: Opaque) {
    let surface = unsafe { &*opaque.cast::<Surface>() };
    let (w, h) = (surface.width, surface.height);
    let width = w as usize * 4;
    let bytes = unsafe {
        std::slice::from_raw_parts(
            surface.data.as_ptr().cast::<u8>(),
            surface.pitch * h as usize,
        )
    };
    let mut frame = Frame::new(w, h);
    // RV32 on little-endian Windows and macOS is BGRX. The fourth byte is
    // padding, so make alpha explicit and discard each row's alignment padding.
    for (out, row) in frame
        .make_mut_bytes()
        .chunks_exact_mut(width)
        .zip(bytes.chunks_exact(surface.pitch))
    {
        for (dst, src) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<4>().0)
        {
            *dst = [src[2], src[1], src[0], 255];
        }
    }
    *surface.output.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
}
pub unsafe extern "C" fn cleanup(opaque: Opaque) {
    unsafe {
        drop(Box::from_raw(opaque.cast::<Surface>()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            cleanup(opaque);
        }
        let frame = mailbox.lock().unwrap().take().unwrap();
        assert_eq!(&frame.as_bytes()[12..16], &[5, 4, 3, 255]);
    }
}
