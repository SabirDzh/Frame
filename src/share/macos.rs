//! NSSharingServicePicker for a file URL, on the AppKit thread.
use slint::winit_030::winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::{
    ffi::{CStr, CString, OsStr, c_char, c_void},
    os::{
        fd::{AsRawFd, IntoRawFd},
        unix::ffi::OsStrExt,
    },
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

// Only use a file reference URL: a normal file URL would follow a different
// file placed at the same name while the picker is open. Foundation can
// resolve this reference to the original object after a rename.
fn reference_path(reference: Id) -> Option<PathBuf> {
    if reference.is_null() {
        return None;
    }
    // SAFETY: reference is an NSURL and the copied filesystem bytes outlive
    // the autoreleased path URL. No Objective-C objects escape this helper.
    unsafe {
        let get = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> Id>(
            objc_msgSend,
        );
        let bytes = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id) -> *const c_char,
        >(objc_msgSend);
        let url = get(reference, sel_registerName(c"filePathURL".as_ptr()));
        if url.is_null() {
            return None;
        }
        let p = bytes(url, sel_registerName(c"fileSystemRepresentation".as_ptr()));
        (!p.is_null()).then(|| PathBuf::from(OsStr::from_bytes(CStr::from_ptr(p).to_bytes())))
    }
}

fn selected_reference(path: &CStr, selection: &super::Selection) -> Option<Id> {
    let expected = selection.check().ok()?;
    if expected.as_os_str().as_bytes() != path.to_bytes() {
        return None;
    }
    // SAFETY: Foundation creates autoreleased NSURLs from the live C string.
    // Validate the reference's resolved path against the original selection.
    unsafe {
        let file_url = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, *const c_char, i8, Id) -> Id,
        >(objc_msgSend);
        let get = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> Id>(
            objc_msgSend,
        );
        let flag = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> i8>(
            objc_msgSend,
        );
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
            return None;
        }
        let reference = get(url, sel_registerName(c"fileReferenceURL".as_ptr()));
        if reference.is_null()
            || flag(reference, sel_registerName(c"isFileReferenceURL".as_ptr())) == 0
            || reference_path(reference)?.canonicalize().ok()? != expected
            || selection.check().ok()? != expected
        {
            return None;
        }
        Some(reference)
    }
}

pub fn show(
    window: &Window,
    path: CString,
    selection: super::Selection,
    card: Option<(f32, f32)>,
) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
        return false;
    };
    let view = raw.ns_view.as_ptr();
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    static PICKER: u8 = 0;
    static HANDLE: u8 = 0;
    let Some(url) = selected_reference(&path, &selection) else {
        return false;
    };
    let Ok(handle) = selection.identity().duplicate_handle() else {
        return false;
    };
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
        let file_handle = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, std::os::raw::c_int, i8) -> Id,
        >(objc_msgSend);
        let present = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, Rect, Id, usize),
        >(objc_msgSend);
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
        // Keep the original open inode alive for as long as this picker owns
        // its reference. NSFileHandle closes the duplicated read-only FD on
        // deallocation; replacing the view's picker or closing its view releases it.
        let guard = zero(
            objc_getClass(c"NSFileHandle".as_ptr()),
            sel_registerName(c"alloc".as_ptr()),
        );
        let guard = file_handle(
            guard,
            sel_registerName(c"initWithFileDescriptor:closeOnDealloc:".as_ptr()),
            handle.as_raw_fd(),
            1,
        );
        if guard.is_null() {
            return false;
        }
        let _owned_by_guard = handle.into_raw_fd();
        zero(guard, sel_registerName(c"autorelease".as_ptr()));
        objc_setAssociatedObject(picker, &HANDLE, guard, 1);
        // Verify both the path and reference at the point of OS handoff; the
        // application cannot guarantee when each external service reads bytes.
        let Ok(expected) = selection.check() else {
            return false;
        };
        if reference_path(url).and_then(|p| p.canonicalize().ok()) != Some(expected)
            || selection.check().is_err()
        {
            return false;
        }
        objc_setAssociatedObject(view, &PICKER, picker, 1); // OBJC_ASSOCIATION_RETAIN_NONATOMIC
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

#[cfg(test)]
mod tests {
    use super::*;
    use local_video_library::volume;
    use std::{fs, time::UNIX_EPOCH};

    #[test]
    fn share_revalidates_foundation_reference_after_path_replacement() {
        // Foundation-only test: no picker, share service or outgoing data.
        unsafe extern "C" {
            fn objc_autoreleasePoolPush() -> Id;
            fn objc_autoreleasePoolPop(pool: Id);
        }
        struct Pool(Id);
        impl Drop for Pool {
            fn drop(&mut self) {
                unsafe { objc_autoreleasePoolPop(self.0) }
            }
        }
        let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
        let temp = crate::common::Temp::new();
        let root = temp.path().canonicalize().unwrap();
        let saved = volume::save_root(&root).unwrap();
        let relative = "Кадр 1.mp4";
        let original = root.join(relative);
        fs::write(&original, b"old").unwrap();
        let mtime = original.metadata().unwrap().modified().unwrap();
        let stamp = mtime.duration_since(UNIX_EPOCH).unwrap().as_nanos() as i64;
        let selection =
            super::super::Selection::new(saved, relative.into(), original.clone(), 3, stamp)
                .unwrap();
        let path = prepare(original.clone()).unwrap();
        let reference = selected_reference(&path, &selection).unwrap();
        assert_eq!(
            reference_path(reference).unwrap().canonicalize().unwrap(),
            original
        );

        let moved = root.join("moved.mp4");
        fs::rename(&original, &moved).unwrap();
        fs::write(&original, b"new").unwrap();
        let still_original = reference_path(reference).unwrap().canonicalize().unwrap();
        assert_eq!(still_original, moved);
        assert_eq!(fs::read(still_original).unwrap(), b"old");
        assert!(selected_reference(&path, &selection).is_none());
        assert_eq!(fs::read(original).unwrap(), b"new");
    }
}
