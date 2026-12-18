//! No replace-existing flags and no permanent deletion fallback.
use std::{io, path::Path};

#[cfg(target_os = "macos")]
pub(super) fn writable(path: &Path) -> bool {
    use std::{
        ffi::{CString, c_char},
        os::unix::ffi::OsStrExt,
    };
    unsafe extern "C" {
        fn access(path: *const c_char, mode: i32) -> i32;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: the C string outlives access(2). Test W_OK | X_OK without
    // writing a probe file. The actual operation still checks OS permissions.
    unsafe { access(path.as_ptr(), 2 | 1) == 0 }
}

#[cfg(windows)]
pub(super) fn writable(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_SUBDIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_ADD_SUBDIRECTORY)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .is_ok()
}

#[cfg(target_os = "macos")]
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::{
        ffi::{CString, c_char},
        os::unix::ffi::OsStrExt,
    };
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
    }
    const RENAME_EXCL: u32 = 0x4;
    const RENAME_NOFOLLOW_ANY: u32 = 0x10;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings live for the duration of this synchronous call.
    if unsafe {
        renamex_np(
            from.as_ptr(),
            to.as_ptr(),
            RENAME_EXCL | RENAME_NOFOLLOW_ANY,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // SAFETY: no COPY_ALLOWED or REPLACE_EXISTING. Both buffers are live and NUL-terminated.
    if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn recycle(file: &Path) -> io::Result<()> {
    use std::{
        ffi::{CString, c_char, c_void},
        os::unix::ffi::OsStrExt,
        ptr::null_mut,
    };
    type Id = *mut c_void;
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Id;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> Id;
        fn objc_autoreleasePoolPop(pool: Id);
    }
    let path = CString::new(file.as_os_str().as_bytes())?;
    let directory = i8::from(file.symlink_metadata()?.is_dir());
    // SAFETY: Foundation signatures from NSFileManager.h and NSURL.h. The
    // worker has its own autorelease pool. No object escapes this call.
    let ok = unsafe {
        let pool = objc_autoreleasePoolPush();
        let zero = std::mem::transmute::<unsafe extern "C" fn(), unsafe extern "C" fn(Id, Id) -> Id>(
            objc_msgSend,
        );
        let url = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, *const c_char, i8, Id) -> Id,
        >(objc_msgSend);
        let trash = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(Id, Id, Id, *mut Id, *mut Id) -> i8,
        >(objc_msgSend);
        let manager = zero(
            objc_getClass(c"NSFileManager".as_ptr()),
            sel_registerName(c"defaultManager".as_ptr()),
        );
        let target = url(
            objc_getClass(c"NSURL".as_ptr()),
            sel_registerName(
                c"fileURLWithFileSystemRepresentation:isDirectory:relativeToURL:".as_ptr(),
            ),
            path.as_ptr(),
            directory,
            null_mut(),
        );
        let ok = !target.is_null()
            && !manager.is_null()
            && trash(
                manager,
                sel_registerName(c"trashItemAtURL:resultingItemURL:error:".as_ptr()),
                target,
                null_mut(),
                null_mut(),
            ) != 0;
        objc_autoreleasePoolPop(pool);
        ok
    };
    if ok {
        Ok(())
    } else {
        Err(io::Error::other("Trash unavailable"))
    }
}

#[cfg(windows)]
pub(super) fn recycle(file: &Path) -> io::Result<()> {
    use windows::{
        Win32::{
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            UI::Shell::{
                BHID_Transfer, FOLDERID_RecycleBinFolder, IShellItem, ITransferSource,
                KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderItem, TSF_NORMAL,
            },
        },
        core::HSTRING,
    };
    // Ask the shell for a recycle operation directly. Never issue a generic
    // delete, including when a removable volume has no Recycle Bin.
    let path = file.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let path = HSTRING::from(path.strip_prefix(r"\\?\").unwrap_or(path));
    // SAFETY: COM and all shell objects are local to the library thread.
    // Drop the scoped interfaces before balancing CoInitializeEx.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io::Error::other)?;
        let result = (|| -> windows::core::Result<()> {
            let item: IShellItem = SHCreateItemFromParsingName(&path, None)?;
            let transfer: ITransferSource =
                item.GetParent()?.BindToHandler(None, &BHID_Transfer)?;
            let bin: IShellItem =
                SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
            transfer.RecycleItem(&item, &bin, TSF_NORMAL.0 as u32)?;
            Ok(())
        })();
        CoUninitialize();
        result.map_err(io::Error::other)
    }
}
