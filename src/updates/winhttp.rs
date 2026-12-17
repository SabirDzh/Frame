//! Synchronous WinHTTP, used only by the release-check thread.
use super::{HOST, MAX_BYTES, RELEASE_PATH, USER_AGENT};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

type Internet = *mut c_void;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_DISABLE_COOKIES: u32 = 1;
const WINHTTP_DISABLE_REDIRECTS: u32 = 2;
const WINHTTP_DISABLE_AUTHENTICATION: u32 = 4;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> Internet;
    fn WinHttpSetTimeouts(
        session: Internet,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
    fn WinHttpConnect(session: Internet, server: *const u16, port: u16, reserved: u32) -> Internet;
    fn WinHttpOpenRequest(
        connection: Internet,
        verb: *const u16,
        path: *const u16,
        version: *const u16,
        referer: *const u16,
        accept: *const *const u16,
        flags: u32,
    ) -> Internet;
    fn WinHttpSetOption(handle: Internet, option: u32, buffer: *mut c_void, len: u32) -> i32;
    fn WinHttpSendRequest(
        request: Internet,
        headers: *const u16,
        len: u32,
        data: *mut c_void,
        data_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: Internet, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: Internet,
        level: u32,
        name: *const u16,
        buffer: *mut c_void,
        size: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(request: Internet, buffer: *mut c_void, size: u32, read: *mut u32) -> i32;
    fn WinHttpCloseHandle(handle: Internet) -> i32;
}

struct Handle(Internet);

impl Handle {
    fn take(handle: Internet) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        // Each non-null handle is owned by a single Handle, closed in reverse order.
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub(super) fn fetch() -> Option<(u32, String)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    // SAFETY: all calls are synchronous. Each input string is NUL-terminated
    // and lives through the call. Output sizes below are in bytes.
    unsafe {
        let session = Handle::take(WinHttpOpen(wide(USER_AGENT).as_ptr(), 0, null(), null(), 0))?;
        if WinHttpSetTimeouts(session.0, 3000, 4000, 3000, 4000) == 0 {
            return None;
        }
        let connection = Handle::take(WinHttpConnect(session.0, wide(HOST).as_ptr(), 443, 0))?;
        let request = Handle::take(WinHttpOpenRequest(
            connection.0,
            wide("GET").as_ptr(),
            wide(RELEASE_PATH).as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let mut disabled =
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
        let mut size = size_of::<u32>() as u32;
        let headers = wide("Accept: application/vnd.github+json\r\n");
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw mut disabled).cast(),
            size,
        ) == 0
            || WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                (headers.len() - 1) as u32,
                null_mut(),
                0,
                0,
                0,
            ) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return None;
        }
        let mut status = 0u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &mut size,
            null_mut(),
        ) == 0
        {
            return None;
        }
        if status != 200 {
            return Some((status, String::new()));
        }
        let mut body = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let mut count = 0u32;
            if Instant::now() >= deadline
                || WinHttpReadData(
                    request.0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut count,
                ) == 0
                || body.len() + count as usize > MAX_BYTES
            {
                return None;
            }
            if count == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..count as usize]);
        }
        Some((status, String::from_utf8(body).ok()?))
    }
}
