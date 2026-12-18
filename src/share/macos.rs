//! NSSharingServicePicker for a file URL, on the AppKit thread.
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::{
    ffi::{CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};

pub type File = CString;
type Id = *mut c_void;
#[repr(C)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Id;
    fn objc_msgSend();
    fn objc_setAssociatedObject(object: Id, key: *const u8, value: Id, policy: usize);
}

pub fn prepare(file: PathBuf) -> Option<CString> {
    CString::new(file.as_os_str().as_bytes()).ok()
}

pub fn show(window: &Window, path: CString, card: Option<(f32, f32)>) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
        return false;
    };
    let view = raw.ns_view.as_ptr();
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    static PICKER: u8 = 0;
    // SAFETY: executed synchronously inside with_winit_window, on the main
    // thread. Use the exact ABI for each ObjC method, including NSRect by
    // value. NSURL copies the file-system representation. The view retains
    // the picker until replaced or the view is destroyed (also on macOS 13+).
    unsafe {
        let zero = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> Id>(
            objc_msgSend,
        );
        let one = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, Id) -> Id,
        >(objc_msgSend);
        let flipped = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id) -> i8,
        >(objc_msgSend);
        let file_url = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, *const c_char, i8, Id) -> Id,
        >(objc_msgSend);
        let present = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, Rect, Id, usize),
        >(objc_msgSend);
        let url = file_url(
            objc_getClass(c"NSURL".as_ptr()),
            sel_registerName(
                c"fileURLWithFileSystemRepresentation:isDirectory:relativeToURL:".as_ptr(),
            ),
            path.as_ptr(),
            0,
            std::ptr::null_mut(),
        );
        if url.is_null() {
            return false;
        }
        let items = one(
            objc_getClass(c"NSArray".as_ptr()),
            sel_registerName(c"arrayWithObject:".as_ptr()),
            url,
        );
        let allocated = zero(
            objc_getClass(c"NSSharingServicePicker".as_ptr()),
            sel_registerName(c"alloc".as_ptr()),
        );
        let picker = one(
            allocated,
            sel_registerName(c"initWithItems:".as_ptr()),
            items,
        );
        if picker.is_null() {
            return false;
        }
        objc_setAssociatedObject(view, &PICKER, picker, 1); // OBJC_ASSOCIATION_RETAIN_NONATOMIC
        zero(picker, sel_registerName(c"autorelease".as_ptr()));
        let (x, y) = card
            .map(|(x, y)| (f64::from(x), f64::from(y)))
            .unwrap_or((size.width - 40., size.height - 102.));
        let flipped = flipped(view, sel_registerName(c"isFlipped".as_ptr())) != 0;
        let anchor = Rect {
            x: x - 20.,
            y: if flipped { y } else { size.height - y } - 20.,
            width: 40.,
            height: 40.,
        };
        present(
            picker,
            sel_registerName(c"showRelativeToRect:ofView:preferredEdge:".as_ptr()),
            anchor,
            view,
            0,
        );
    }
    true
}
