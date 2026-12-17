//! Build-time generator for the curated LibVLC plug-ins in the macOS package.
//! Use the selected LibVLC slice's cache writer, just like VLC's cachegen.
use std::ffi::{CStr, c_char, c_int, c_void};

#[link(name = "vlc")]
unsafe extern "C" {
    fn libvlc_new(argc: c_int, argv: *const *const c_char) -> *mut c_void;
    fn libvlc_release(instance: *mut c_void);
}

fn main() {
    let args = [
        c"--ignore-config",
        c"--quiet",
        c"--no-metadata-network-access",
        c"--reset-plugins-cache",
        c"--",
    ]
    .map(CStr::as_ptr);
    // SAFETY: Arguments live until release. This tool opens no media.
    let instance = unsafe { libvlc_new(args.len() as c_int, args.as_ptr()) };
    assert!(
        !instance.is_null(),
        "LibVLC could not prepare the module cache"
    );
    unsafe { libvlc_release(instance) };
}
