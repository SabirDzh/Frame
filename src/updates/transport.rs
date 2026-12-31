//! GitHub update transport. A release supplies an asset ID,
//! never a URL, a filename on disk or arguments for an installer.
use super::{Asset, HOST, MAX_BYTES, RELEASE_PATH};
use std::{
    io,
    process::Child,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// One token per job. Killing the owned process wakes a pending header
/// or body read immediately, even when the network delivers no more bytes.
#[derive(Default)]
pub(crate) struct DownloadCancel {
    requested: AtomicBool,
    active: Mutex<Option<Child>>,
}

impl DownloadCancel {
    pub(crate) fn cancel(&self) {
        self.requested.store(true, Ordering::Release);
        if let Some(child) = self.active.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    fn check(&self) -> io::Result<()> {
        if self.cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }
}

const CDN: &str = "release-assets.githubusercontent.com";
const MAX_LOCATION: usize = 16 * 1024;

pub(super) struct Response {
    pub status: u32,
    pub location: Option<String>,
}

pub(super) fn fetch(cancel: Option<&DownloadCancel>) -> Option<(u32, String)> {
    let mut body = Vec::new();
    let mut receive = |block: &[u8]| {
        if body.len() + block.len() > MAX_BYTES {
            return Err(io::Error::other("Release metadata too large"));
        }
        body.extend_from_slice(block);
        Ok(())
    };
    let result = if let Some(cancel) = cancel {
        curl::get(HOST, RELEASE_PATH, MAX_BYTES, &mut receive, cancel)
    } else {
        #[cfg(windows)]
        let result = super::winhttp::get(HOST, RELEASE_PATH, MAX_BYTES, &mut receive);
        #[cfg(not(windows))]
        let result = curl::get(
            HOST,
            RELEASE_PATH,
            MAX_BYTES,
            &mut receive,
            &DownloadCancel::default(),
        );
        result
    }
    .ok()?;
    Some((result.status, String::from_utf8(body).ok()?))
}

fn cdn_path(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://")?.strip_prefix(CDN)?;
    (path.starts_with("/github-production-release-asset/")
        && path.len() < MAX_LOCATION
        && path
            .bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'\\' | b'#')))
    .then_some(path)
}

pub(super) fn download(
    asset: &Asset,
    cancel: &DownloadCancel,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let path = format!("/repos/SabirDzh/Frame/releases/assets/{}", asset.id);
    github_binary(&path, asset.size, cancel, sink)
}

pub(crate) fn github_binary(
    path: &str,
    size: usize,
    cancel: &DownloadCancel,
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut result = curl::get(HOST, path, size, sink, cancel)?;
    if result.status == 302 {
        let path = result
            .location
            .as_deref()
            .and_then(cdn_path)
            .ok_or_else(|| io::Error::other("Invalid GitHub asset redirect"))?;
        result = curl::get(CDN, path, size, sink, cancel)?;
    }
    if result.status != 200 {
        return Err(io::Error::other("GitHub download unavailable"));
    }
    Ok(())
}

pub(crate) use curl::command as system_curl;

mod curl {
    use super::*;
    use crate::updates::USER_AGENT;
    use std::{
        io::{BufRead, BufReader, Read},
        process::{Command, Stdio},
    };

    fn headers(input: &mut impl BufRead) -> io::Result<Response> {
        let invalid = || io::Error::other("Invalid HTTP headers");
        let mut lines = input.take(64 * 1024).lines();
        let first = lines.next().ok_or_else(invalid)??;
        let status = first
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|n| n.parse().ok())
            .ok_or_else(invalid)?;
        let mut location = None;
        for line in lines {
            let line = line?;
            if line.is_empty() {
                return Ok(Response { status, location });
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("location")
            {
                if location.is_some() || value.len() > MAX_LOCATION {
                    return Err(invalid());
                }
                location = Some(value.trim().to_owned());
            }
        }
        Err(invalid())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn command() -> io::Result<Command> {
        Ok(Command::new("/usr/bin/curl"))
    }

    #[cfg(windows)]
    pub(crate) fn command() -> io::Result<Command> {
        use std::{
            ffi::OsString,
            os::windows::{ffi::OsStringExt, process::CommandExt},
            path::PathBuf,
        };
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
        }
        // Never resolve an installer dependency through PATH or the working directory.
        let mut buf = [0u16; 1024];
        // SAFETY: the API receives the actual writable capacity in UTF-16 units.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 || n >= buf.len() {
            return Err(io::Error::other("Missing system directory"));
        }
        let dir = PathBuf::from(OsString::from_wide(&buf[..n]));
        let mut cmd = Command::new(dir.join("curl.exe"));
        cmd.current_dir(dir).creation_flags(CREATE_NO_WINDOW);
        Ok(cmd)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub(crate) fn command() -> io::Result<Command> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn get(
        host: &str,
        path: &str,
        limit: usize,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancel: &DownloadCancel,
    ) -> io::Result<Response> {
        cancel.check()?;
        let meta = path == RELEASE_PATH;
        // Never load a curlrc, use URL globbing or follow a redirect implicitly.
        let mut cmd = command()?;
        cmd.args([
            "-q",
            "--silent",
            "--globoff",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            if meta { "10" } else { "300" },
            "--speed-limit",
            "1024",
            "--speed-time",
            "20",
            "--max-filesize",
            &limit.to_string(),
            "--user-agent",
            USER_AGENT,
            "--header",
            if meta {
                "Accept: application/vnd.github+json"
            } else {
                "Accept: application/octet-stream"
            },
            "--suppress-connect-headers",
            "--dump-header",
            "-",
            &format!("https://{host}{path}"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
        run(&mut cmd, sink, cancel)
    }

    fn run(
        cmd: &mut Command,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        cancel: &DownloadCancel,
    ) -> io::Result<Response> {
        let stdout = {
            let mut slot = cancel.active.lock().unwrap();
            cancel.check()?;
            if slot.is_some() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let mut child = cmd.stdout(Stdio::piped()).spawn()?;
            let stdout = child.stdout.take().unwrap();
            *slot = Some(child);
            stdout
        };
        let read = || -> io::Result<Response> {
            let mut reader = BufReader::new(stdout);
            let response = headers(&mut reader)?;
            if response.status == 200 {
                let mut buf = [0; 65536];
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    cancel.check()?;
                    sink(&buf[..n])?;
                }
            }
            Ok(response)
        };
        let result = read();
        let mut child = cancel.active.lock().unwrap().take().unwrap();
        let complete = matches!(&result, Ok(r) if r.status == 200);
        if !complete {
            let _ = child.kill();
        }
        let status = child.wait()?;
        cancel.check()?;
        if complete && !status.success() {
            return Err(io::Error::other("Download interrupted"));
        }
        result
    }

    #[cfg(all(test, target_os = "macos"))]
    #[test]
    fn download_cancels_stalled_headers_and_body() {
        use std::{
            thread,
            time::{Duration, Instant},
        };
        for headers in ["", "HTTP/1.1 200 OK\r\n\r\nx"] {
            let cancel = DownloadCancel::default();
            let (tx, rx) = std::sync::mpsc::channel();
            thread::scope(|scope| {
                let request = scope.spawn(|| {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-c", &format!("printf '{headers}'; exec /bin/sleep 5")]);
                    run(
                        &mut cmd,
                        &mut |_| {
                            tx.send(()).unwrap();
                            Ok(())
                        },
                        &cancel,
                    )
                });
                if !headers.is_empty() {
                    rx.recv_timeout(Duration::from_secs(2)).unwrap();
                } else {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while cancel.active.lock().unwrap().is_none() {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                thread::sleep(Duration::from_millis(20));
                let start = Instant::now();
                cancel.cancel();
                assert!(
                    matches!(request.join().unwrap(), Err(e) if e.kind() == io::ErrorKind::Interrupted)
                );
                assert!(start.elapsed() < Duration::from_secs(1));
                assert!(cancel.active.lock().unwrap().is_none());
                assert!(
                    matches!(run(&mut Command::new("must-not-run"), &mut |_| Ok(()), &cancel), Err(e) if e.kind() == io::ErrorKind::Interrupted)
                );
            });
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_release_cdn_can_receive_a_second_request() {
        let good =
            "https://release-assets.githubusercontent.com/github-production-release-asset/42/x?y=z";
        assert!(super::cdn_path(good).is_some());
        for url in [
            good.replace("https:", "http:"),
            good.replace(".com/", ".com.example/"),
            good.replace(".com/", ".com@other/"),
            good.replace(".com/", ".com:80/"),
            good.replace("/github-", "/other-"),
            good.replace("/42", "/\\other"),
            good.replace("x?", "x\n?"),
        ] {
            assert!(super::cdn_path(&url).is_none());
        }
    }
}
