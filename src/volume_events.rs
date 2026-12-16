// Device arrival/removal is event-driven. Re-resolve the saved GUID on the
// library thread. Never enumerate drives from the GUI event handler.
use super::Request;
pub use platform::listen;
use std::sync::mpsc::Sender;

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        ptr, thread,
    };

    // Darwin sys/event.h, kevent64_s.
    #[repr(C)]
    #[derive(Default, Copy, Clone)]
    struct Event {
        ident: u64,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: i64,
        udata: u64,
        ext: [u64; 2],
    }
    unsafe extern "C" {
        fn kqueue() -> i32;
        fn kevent64(
            fd: i32,
            changes: *const Event,
            count: i32,
            out: *mut Event,
            capacity: i32,
            flags: u32,
            timeout: *const std::ffi::c_void,
        ) -> i32;
    }
    const FS: i16 = -9;
    const USER: i16 = -10;
    const ADD_CLEAR: u16 = 0x21;
    const ERROR: u16 = 0x4000;
    const TRIGGER: u32 = 0x01000000;

    pub struct Listener {
        queue: OwnedFd,
        thread: Option<thread::JoinHandle<()>>,
    }
    impl Drop for Listener {
        fn drop(&mut self) {
            let quit = Event {
                filter: USER,
                fflags: TRIGGER,
                ..Default::default()
            };
            if unsafe {
                kevent64(
                    self.queue.as_raw_fd(),
                    &quit,
                    1,
                    ptr::null_mut(),
                    0,
                    0,
                    ptr::null(),
                )
            } == 0
                && let Some(thread) = self.thread.take()
            {
                let _ = thread.join();
            }
        }
    }
    pub fn listen(tx: Sender<Request>) -> Option<Listener> {
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return None;
        }
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let watch = [
            Event {
                filter: FS,
                flags: ADD_CLEAR,
                ..Default::default()
            },
            Event {
                filter: USER,
                flags: ADD_CLEAR,
                ..Default::default()
            },
        ];
        if unsafe { kevent64(fd, watch.as_ptr(), 2, ptr::null_mut(), 0, 0, ptr::null()) } != 0 {
            return None;
        }
        let thread = thread::Builder::new()
            .name("volume-events".into())
            .spawn(move || {
                let mut event = Event::default();
                loop {
                    let rc = unsafe { kevent64(fd, ptr::null(), 0, &mut event, 1, 0, ptr::null()) };
                    if rc < 0
                        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    if rc != 1 || event.filter == USER || event.flags & ERROR != 0 {
                        break;
                    }
                    if event.filter == FS && tx.send(Request::Check).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Listener {
            queue,
            thread: Some(thread),
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{cell::RefCell, ffi::c_void, ptr::null_mut};
    type Handle = *mut c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: Handle,
            menu: Handle,
            module: Handle,
            data: Handle,
        ) -> Handle;
        fn SetWindowLongPtrW(hwnd: Handle, index: i32, value: isize) -> isize;
        fn CallWindowProcW(proc: isize, hwnd: Handle, msg: u32, w: usize, l: isize) -> isize;
        fn DestroyWindow(hwnd: Handle) -> i32;
    }
    thread_local! {
        static LISTENER: RefCell<Option<(Sender<Request>,isize)>> = const { RefCell::new(None) };
    }
    unsafe extern "system" fn events(hwnd: Handle, msg: u32, w: usize, l: isize) -> isize {
        let original = LISTENER.with_borrow(|slot| {
            if let Some((tx, original)) = slot {
                if msg == 0x0219 {
                    let _ = tx.send(Request::Check);
                } // WM_DEVICECHANGE
                *original
            } else {
                0
            }
        });
        unsafe { CallWindowProcW(original, hwnd, msg, w, l) }
    }

    pub struct Listener(Handle);
    impl Drop for Listener {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
            LISTENER.replace(None);
        }
    }
    pub fn listen(tx: Sender<Request>) -> Option<Listener> {
        // Only a top-level window receives broadcast volume changes. The stock
        // STATIC window, with WS_VISIBLE unset, shares Slint's GUI message loop.
        let class = [83, 84, 65, 84, 73, 67, 0];
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let original = unsafe { SetWindowLongPtrW(hwnd, -4, events as *const () as isize) };
        if original == 0 {
            unsafe {
                DestroyWindow(hwnd);
            }
            return None;
        }
        LISTENER.replace(Some((tx, original)));
        Some(Listener(hwnd))
    }
}
