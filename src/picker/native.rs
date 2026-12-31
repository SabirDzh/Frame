//! Platform dialogs run synchronously on the window thread.
use slint::winit_030::winit::window::Window;
use std::path::PathBuf;

#[cfg(target_os = "macos")]
pub fn picture(_: &Window) -> Option<PathBuf> {
    open_panel(false)
}

#[cfg(target_os = "macos")]
pub fn folder(_: &Window) -> Option<PathBuf> {
    open_panel(true)
}

#[cfg(target_os = "macos")]
fn open_panel(directory: bool) -> Option<PathBuf> {
    use std::{
        ffi::{CStr, OsStr, c_char, c_void},
        os::unix::ffi::OsStrExt,
    };
    type Id = *mut c_void;
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Id;
        fn objc_msgSend();
    }
    // SAFETY: Main AppKit thread. The panel and URL are autoreleased. Copy
    // the filesystem bytes before returning to the application event loop.
    unsafe {
        let get = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> Id>(
            objc_msgSend,
        );
        let run = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id) -> isize,
        >(objc_msgSend);
        let sel = |name: &CStr| sel_registerName(name.as_ptr());
        let panel = get(objc_getClass(c"NSOpenPanel".as_ptr()), sel(c"openPanel"));
        if directory {
            let set_bool = std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(Id, Id, i8),
            >(objc_msgSend);
            set_bool(panel, sel(c"setCanChooseFiles:"), 0);
            set_bool(panel, sel(c"setCanChooseDirectories:"), 1);
            set_bool(panel, sel(c"setAllowsMultipleSelection:"), 0);
            set_bool(panel, sel(c"setCanCreateDirectories:"), 0);
        } else {
            let string = std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(Id, Id, *const c_char) -> Id,
            >(objc_msgSend);
            let set = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id, Id)>(
                objc_msgSend,
            );
            let types = get(objc_getClass(c"NSMutableArray".as_ptr()), sel(c"array"));
            for ext in [c"jpg", c"jpeg", c"png"] {
                let value = string(
                    objc_getClass(c"NSString".as_ptr()),
                    sel(c"stringWithUTF8String:"),
                    ext.as_ptr(),
                );
                set(types, sel(c"addObject:"), value);
            }
            set(panel, sel(c"setAllowedFileTypes:"), types);
        }
        if run(panel, sel(c"runModal")) != 1 {
            return None;
        }
        let url = get(panel, sel(c"URL"));
        let ptr = get(url, sel(c"fileSystemRepresentation")).cast::<c_char>();
        if ptr.is_null() {
            return None;
        }
        Some(PathBuf::from(OsStr::from_bytes(
            CStr::from_ptr(ptr).to_bytes(),
        )))
    }
}

#[cfg(windows)]
pub fn picture(window: &Window) -> Option<PathBuf> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::*;
    let RawWindowHandle::Win32(raw) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    let mut name = vec![0u16; 32768];
    let filter: Vec<_> = "PNG, JPEG\0*.png;*.jpg;*.jpeg\0\0".encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: raw.hwnd.get() as _,
        lpstrFile: name.as_mut_ptr(),
        nMaxFile: name.len() as u32,
        lpstrFilter: filter.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
        ..Default::default()
    };
    // SAFETY: The owner, the UTF-16 filter and the output buffer live through the modal call.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return None;
    }
    Some(OsString::from_wide(&name[..name.iter().position(|&n| n == 0)?]).into())
}

#[cfg(windows)]
pub fn folder(window: &Window) -> Option<PathBuf> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows::Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST,
            FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
        },
    };
    let RawWindowHandle::Win32(raw) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: balances the successful call on this UI thread.
            unsafe { CoUninitialize() };
        }
    }
    // SAFETY: the owner lives throughout Show. Copy the path before releasing
    // the shell's task allocation and drop the dialog before leaving COM.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog
            .SetOptions(
                dialog.GetOptions().ok()?
                    | FOS_PICKFOLDERS
                    | FOS_FORCEFILESYSTEM
                    | FOS_PATHMUSTEXIST
                    | FOS_NOCHANGEDIR
                    | FOS_DONTADDTORECENT,
            )
            .ok()?;
        dialog.Show(Some(HWND(raw.hwnd.get() as _))).ok()?;
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let path = OsString::from_wide(name.as_wide());
        CoTaskMemFree(Some(name.0.cast()));
        Some(path.into())
    }
}
