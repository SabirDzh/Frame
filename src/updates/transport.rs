//! The only entry points to the network. A release supplies an asset ID,
//! never a URL, a filename on disk or arguments for an installer.
use super::{Asset, HOST, MAX_BYTES, RELEASE_PATH};
use std::io;

const CDN: &str = "release-assets.githubusercontent.com";
const MAX_LOCATION: usize = 16 * 1024;

pub(super) struct Response {
    pub status: u32,
    pub location: Option<String>,
}

#[cfg(windows)]
use super::winhttp::get;
#[cfg(target_os = "macos")]
use mac::get;

pub(super) fn fetch() -> Option<(u32, String)> {
    let mut body = Vec::new();
    let result = get(HOST, RELEASE_PATH, MAX_BYTES, &mut |block| {
        if body.len() + block.len() > MAX_BYTES {
            return Err(io::Error::other("Release metadata too large"));
        }
        body.extend_from_slice(block);
        Ok(())
    })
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
    sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let path = format!("/repos/SabirDzh/Frame/releases/assets/{}", asset.id);
    let mut result = get(HOST, &path, asset.size, sink)?;
    if result.status == 302 {
        let path = result
            .location
            .as_deref()
            .and_then(cdn_path)
            .ok_or_else(|| io::Error::other("Invalid GitHub asset redirect"))?;
        result = get(CDN, path, asset.size, sink)?;
    }
    if result.status != 200 {
        return Err(io::Error::other("GitHub download unavailable"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod mac {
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

    pub(super) fn get(
        host: &str,
        path: &str,
        limit: usize,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Response> {
        let meta = path == RELEASE_PATH;
        // Never load a curlrc, use URL globbing or follow a redirect implicitly.
        let mut child = Command::new("/usr/bin/curl")
            .args([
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
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut read = || -> io::Result<Response> {
            let mut reader = BufReader::new(child.stdout.take().unwrap());
            let response = headers(&mut reader)?;
            if response.status == 200 {
                let mut buf = [0; 65536];
                loop {
                    let n = reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    sink(&buf[..n])?;
                }
            }
            Ok(response)
        };
        let result = read();
        if !matches!(&result, Ok(r) if r.status == 200) {
            let _ = child.kill();
            let _ = child.wait();
        } else if !child.wait()?.success() {
            return Err(io::Error::other("Download interrupted"));
        }
        result
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn get(
    _: &str,
    _: &str,
    _: usize,
    _: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Response> {
    Err(io::Error::other("Unsupported platform"))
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
