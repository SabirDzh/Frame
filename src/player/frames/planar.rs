//! Apple Accelerate's vImage ABI (vImage_Types.h, Conversion.h, Geometry.h).
//! Keep VLC's I420 layout through the card resize and write RGBA straight
//! into the Slint buffer. No additional RGB image or window access here.
use crate::scanner::media_tools::ColorMatrix;
use std::ffi::c_void;

// kvImageDoNotTile. Let VLC parallelize decoding. Splitting every plane
// across more workers costs CPU time and wakes those cores at video rate.
const DO_NOT_TILE: u32 = 16;

#[repr(C)]
struct Buffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

#[repr(C, align(16))]
struct Conversion([u8; 128]);

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    static kvImage_YpCbCrToARGBMatrix_ITU_R_601_4: *const c_void;
    static kvImage_YpCbCrToARGBMatrix_ITU_R_709_2: *const c_void;
    fn vImageConvert_YpCbCrToARGB_GenerateConversion(
        matrix: *const c_void,
        range: *const [i32; 8],
        info: *mut Conversion,
        input: u32,
        output: u32,
        flags: u32,
    ) -> isize;
    fn vImageScale_Planar8(src: &Buffer, dst: &Buffer, scratch: *mut c_void, flags: u32) -> isize;
    fn vImageConvert_420Yp8_Cb8_Cr8ToARGB8888(
        y: &Buffer,
        cb: &Buffer,
        cr: &Buffer,
        dst: &Buffer,
        info: &Conversion,
        permute: *const [u8; 4],
        alpha: u8,
        flags: u32,
    ) -> isize;
}

pub(super) struct Planar {
    info: Conversion,
    scaled: Vec<u8>,
}

impl Planar {
    pub fn new(matrix: ColorMatrix) -> Option<Self> {
        let mut info = Conversion([0; 128]);
        // SAFETY: vImage's 8-bit video-range table, 420Yp8_Cb8_Cr8 (3)
        // to ARGB8888 (0). The conversion is immutable after generation.
        let result = unsafe {
            let matrix = match matrix {
                ColorMatrix::Bt601 => kvImage_YpCbCrToARGBMatrix_ITU_R_601_4,
                ColorMatrix::Bt709 => kvImage_YpCbCrToARGBMatrix_ITU_R_709_2,
            };
            vImageConvert_YpCbCrToARGB_GenerateConversion(
                matrix,
                &[16, 128, 235, 240, 255, 0, 255, 1],
                &mut info,
                3,
                0,
                0,
            )
        };
        (result == 0).then(|| Self {
            info,
            scaled: Vec::new(),
        })
    }

    pub fn render(
        &mut self,
        data: &[u8],
        planes: &[super::Plane; 3],
        frame: &mut super::Frame,
    ) -> bool {
        let w = frame.width() as usize;
        let h = frame.height() as usize;
        let mut input = planes.map(|plane| Buffer {
            data: data[plane.offset..].as_ptr().cast_mut().cast(),
            width: plane.width,
            height: plane.height,
            row_bytes: plane.pitch,
        });
        if input[0].width != w || input[0].height != h {
            self.scaled.resize(w * h * 3 / 2, 0);
            let mut rest = self.scaled.as_mut_slice();
            for (i, plane) in input.iter_mut().enumerate() {
                let (width, height) = if i == 0 { (w, h) } else { (w / 2, h / 2) };
                let (out, tail) = rest.split_at_mut(width * height);
                rest = tail;
                let dst = Buffer {
                    data: out.as_mut_ptr().cast(),
                    width,
                    height,
                    row_bytes: width,
                };
                // SAFETY: disjoint scratch planes with one byte per sample.
                if unsafe { vImageScale_Planar8(plane, &dst, std::ptr::null_mut(), DO_NOT_TILE) }
                    != 0
                {
                    return false;
                }
                *plane = dst;
            }
        }
        let dst = Buffer {
            data: frame.make_mut_bytes().as_mut_ptr().cast(),
            width: w,
            height: h,
            row_bytes: w * 4,
        };
        // SAFETY: input and destination are disjoint, all three plane buffers
        // live through this call. Map ARGB to RGBA and set opaque alpha.
        unsafe {
            vImageConvert_420Yp8_Cb8_Cr8ToARGB8888(
                &input[0],
                &input[1],
                &input[2],
                &dst,
                &self.info,
                &[1, 2, 3, 0],
                255,
                DO_NOT_TILE,
            ) == 0
        }
    }
}

// Accelerate's default resampling kernel is Lanczos-3. All four components
// are scaled independently. The caller swizzles BGRX to opaque RGBA.
pub(super) fn scale_packed(bytes: &[u8], plane: super::Plane, frame: &mut super::Frame) -> bool {
    unsafe extern "C" {
        fn vImageScale_ARGB8888(
            src: &Buffer,
            dst: &Buffer,
            scratch: *mut c_void,
            flags: u32,
        ) -> isize;
    }
    let input = Buffer {
        data: bytes.as_ptr().cast_mut().cast(),
        height: plane.height,
        width: plane.width,
        row_bytes: plane.pitch,
    };
    let output = Buffer {
        data: frame.make_mut_bytes().as_mut_ptr().cast(),
        height: frame.height() as usize,
        width: frame.width() as usize,
        row_bytes: frame.width() as usize * 4,
    };
    // SAFETY: VLC supplies a live, padded 4-byte input plane. The unique
    // output has exactly width*height*4 bytes and cannot alias that plane.
    unsafe { vImageScale_ARGB8888(&input, &output, std::ptr::null_mut(), 0) == 0 }
}
