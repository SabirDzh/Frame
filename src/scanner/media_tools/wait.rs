//! Wake on process exit. The callback also checks cancellation and the time
//! left on the current operation, so a stalled tool remains interruptible.
use std::{
    io,
    process::{Child, ExitStatus},
    time::Duration,
};

pub(super) fn wait_for_exit(
    child: &mut Child,
    mut remaining: impl FnMut() -> io::Result<Duration>,
) -> io::Result<ExitStatus> {
    #[cfg(target_os = "macos")]
    let queue = {
        let watch = darwin::watch(child.id());
        // A very short probe may have exited before NOTE_EXIT was attached.
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        watch?
    };
    loop {
        let timeout = remaining()?.min(Duration::from_millis(15));
        #[cfg(target_os = "macos")]
        let exited = darwin::exited(&queue, timeout)?;
        #[cfg(windows)]
        let exited = exited(child, timeout)?;
        if exited {
            return child.wait();
        }
    }
}

#[cfg(windows)]
fn exited(child: &Child, timeout: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::WaitForSingleObject,
    };
    let ms = timeout.as_nanos().div_ceil(1_000_000) as u32;
    // The borrowed process handle stays open throughout this bounded wait.
    match unsafe { WaitForSingleObject(child.as_raw_handle(), ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "macos")]
mod darwin {
    use super::*;
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        ptr,
    };

    // Darwin sys/event.h (kevent64_s) and sys/_types/_timespec.h.
    #[repr(C)]
    #[derive(Default)]
    struct Event {
        ident: u64,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: i64,
        udata: u64,
        ext: [u64; 2],
    }

    #[repr(C)]
    struct Timespec {
        seconds: i64,
        nanos: i64,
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
            timeout: *const Timespec,
        ) -> i32;
    }

    const EVFILT_PROC: i16 = -5;
    const EV_ADD: u16 = 0x01;
    const EV_ONESHOT: u16 = 0x10;
    const EV_ERROR: u16 = 0x4000;
    const NOTE_EXIT: u32 = 0x80000000;

    pub(super) fn watch(pid: u32) -> io::Result<OwnedFd> {
        let fd = unsafe { kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // kqueue returned a fresh descriptor owned by this invocation.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let change = Event {
            ident: u64::from(pid),
            filter: EVFILT_PROC,
            flags: EV_ADD | EV_ONESHOT,
            fflags: NOTE_EXIT,
            ..Default::default()
        };
        if unsafe { kevent64(fd, &change, 1, ptr::null_mut(), 0, 0, ptr::null()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(queue)
    }

    pub(super) fn exited(queue: &OwnedFd, timeout: Duration) -> io::Result<bool> {
        let ts = Timespec {
            seconds: 0,
            nanos: timeout.as_nanos() as i64,
        };
        let mut event = Event::default();
        let rc = unsafe { kevent64(queue.as_raw_fd(), ptr::null(), 0, &mut event, 1, 0, &ts) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        if event.flags & EV_ERROR != 0 {
            return Err(io::Error::from_raw_os_error(event.data as i32));
        }
        Ok(rc > 0 && event.fflags & NOTE_EXIT != 0)
    }
}
