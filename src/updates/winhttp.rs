//! Synchronous WinHTTP, used only on the release/update worker.
use super::{RELEASE_PATH, USER_AGENT, transport::Response};
use std::ffi::c_void;
use std::io;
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

pub(super) fn get(
    host: &str,
    path: &str,
    _limit: usize,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Response> {
    let bad = || io::Error::other("WinHTTP request failed");
    let meta = path == RELEASE_PATH;
    let deadline = Instant::now() + Duration::from_secs(if meta { 10 } else { 300 });
    // SAFETY: all calls are synchronous. Each input string is NUL-terminated
    // and lives through the call. Output sizes below are in bytes.
    unsafe {
        let session = Handle::take(WinHttpOpen(wide(USER_AGENT).as_ptr(), 0, null(), null(), 0))
            .ok_or_else(bad)?;
        if WinHttpSetTimeouts(session.0, 3000, 5000, 3000, if meta { 4000 } else { 18000 }) == 0 {
            return Err(bad());
        }
        let connection =
            Handle::take(WinHttpConnect(session.0, wide(host).as_ptr(), 443, 0)).ok_or_else(bad)?;
        let request = Handle::take(WinHttpOpenRequest(
            connection.0,
            wide("GET").as_ptr(),
            wide(path).as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))
        .ok_or_else(bad)?;
        let mut disabled =
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
        let mut size = size_of::<u32>() as u32;
        let headers = wide(if meta {
            "Accept: application/vnd.github+json\r\n"
        } else {
            "Accept: application/octet-stream\r\n"
        });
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
            return Err(bad());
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
            return Err(bad());
        }
        if status != 200 {
            let location = if status == 302 {
                const WINHTTP_QUERY_LOCATION: u32 = 33;
                let mut url = [0u16; 16384];
                let mut len = size_of_val(&url) as u32;
                if WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    null(),
                    url.as_mut_ptr().cast(),
                    &mut len,
                    null_mut(),
                ) == 0
                    || len as usize > size_of_val(&url)
                {
                    return Err(bad());
                }
                Some(String::from_utf16(&url[..len as usize / 2]).map_err(|_| bad())?)
            } else {
                None
            };
            return Ok(Response { status, location });
        }
        let mut buffer = [0u8; 65536];
        loop {
            let mut count = 0u32;
            if Instant::now() >= deadline
                || WinHttpReadData(
                    request.0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut count,
                ) == 0
            {
                return Err(bad());
            }
            if count == 0 {
                break;
            }
            sink(&buffer[..count as usize])?;
        }
        Ok(Response {
            status,
            location: None,
        })
    }
}
