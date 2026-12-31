//! Constrained Disk requests. No redirects, inherited curl configuration,
//! bearer URLs, or OAuth credentials on the curl command line.
use super::{Result, Token, cancelled, unavailable};
use local_video_library::locale::tr;
use std::{
    io::{Read, Write},
    path::Path,
    process::Stdio,
    sync::atomic::Ordering,
    thread,
    time::Duration,
};

pub(super) fn valid_token(s: &str) -> bool {
    (8..=512).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.=".contains(&b))
}

fn uploader(url: &str) -> bool {
    let Some((host, path)) = url.strip_prefix("https://").and_then(|u| u.split_once('/')) else {
        return false;
    };
    let host = host.strip_suffix(":443").unwrap_or(host);
    let prefix = host
        .strip_suffix(".disk.yandex.net")
        .or_else(|| host.strip_suffix(".disk.yandex.ru"));
    prefix.is_some_and(|s| {
        s.starts_with("uploader") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) && !path.is_empty()
        && url.len() <= 4096
        && url
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"\"\\#".contains(&b))
}

pub(super) enum Request<'a> {
    Link,
    Upload(&'a str, &'a Path),
    Publish,
    Metadata,
    Folder,
    Inspect,
    Unpublish,
    Trash,
}
impl Request<'_> {
    pub fn cleanup(&self) -> bool {
        matches!(
            self,
            Self::Folder | Self::Inspect | Self::Unpublish | Self::Trash
        )
    }
    fn config(&self, id: &str, auth: &str) -> Result<String> {
        if let Self::Upload(url, _) = self {
            if !uploader(url) {
                return Err(unavailable());
            }
            return Ok(format!(
                "url = \"{url}\"\nheader = \"Content-Type: video/mp4\"\n"
            ));
        }
        let (method, path, extra) = match self {
            Self::Folder => ("GET", "", "&fields=resource_id"),
            Self::Link => ("GET", "/upload", "&overwrite=false&fields=href"),
            Self::Publish => ("PUT", "/publish", ""),
            Self::Metadata | Self::Inspect => (
                "GET",
                "",
                "&fields=resource_id,public_url,public_key,sha256",
            ),
            Self::Unpublish => ("PUT", "/unpublish", ""),
            Self::Trash => ("DELETE", "", "&permanently=false"),
            Self::Upload(..) => unreachable!(),
        };
        if !valid_token(auth) || !super::valid_id(id) {
            return Err(unavailable());
        }
        let object = if matches!(self, Self::Folder) {
            String::new()
        } else {
            format!("frame-vot-{id}.mp4")
        };
        Ok(format!(
            "request = \"{method}\"\nurl = \"https://cloud-api.yandex.net/v1/disk/resources{path}?path=app%3A%2F{object}{extra}\"\nheader = \"Authorization: OAuth {auth}\"\n"
        ))
    }
}
pub(super) trait Transport {
    fn send(&self, id: &str, request: Request<'_>) -> Result<(u16, String)>;
}
pub(super) struct Disk<'a> {
    pub auth: &'a str,
    pub token: &'a Token,
}

impl Transport for Disk<'_> {
    fn send(&self, id: &str, req: Request<'_>) -> Result<(u16, String)> {
        let cancel = || !req.cleanup() && self.token.load(Ordering::Acquire);
        if cancel() {
            return Err(cancelled());
        }
        let config = req.config(id, self.auth)?;
        let mut cmd = crate::updates::system_curl().map_err(|_| unavailable())?;
        cmd.env_clear();
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", root);
        }
        let timeout = if req.cleanup() {
            "6"
        } else if matches!(req, Request::Upload(..)) {
            "5400"
        } else {
            "25"
        };
        cmd.args([
            "-q",
            "--silent",
            "--globoff",
            "--proto",
            "=https",
            "--connect-timeout",
            "5",
            "--max-time",
            timeout,
            "--speed-limit",
            "1024",
            "--speed-time",
            "30",
            "--max-filesize",
            "65536",
            "--user-agent",
            concat!("Frame/", env!("CARGO_PKG_VERSION")),
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
        ]);
        if let Request::Upload(_, file) = req {
            // The input is the app-generated MP4, never an arbitrary media path.
            cmd.arg("--upload-file").arg(file);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| unavailable())?;
        let sent = child.stdin.take().unwrap().write_all(config.as_bytes());
        let stdout = child.stdout.take().unwrap();
        let reader = thread::Builder::new().spawn(move || {
            let mut reply = String::new();
            stdout.take(65541).read_to_string(&mut reply).map(|_| reply)
        });
        let result = loop {
            if sent.is_err() || reader.is_err() || cancel() {
                break false;
            }
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => thread::sleep(Duration::from_millis(60)),
                Err(_) => break false,
            }
        };
        if !result {
            let _ = child.kill();
            let _ = child.wait();
        }
        let reply = reader.ok().and_then(|t| t.join().ok()?.ok());
        if cancel() {
            return Err(cancelled());
        }
        let reply = reply
            .filter(|r| result && r.len() <= 65540)
            .ok_or_else(unavailable)?;
        let (body, status) = reply.rsplit_once('\n').ok_or_else(unavailable)?;
        let code = status.parse().map_err(|_| unavailable())?;
        match code {
            401 | 403 if !matches!(req, Request::Upload(..)) => Err(super::invalid_token()),
            423 | 429 | 507 => Err(tr(
                "Проверьте свободное место и лимиты Яндекс Диска.",
                "Check Yandex Disk space and limits.",
            )),
            _ => Ok((code, body.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vot_disk_isolates_credentials_and_uploads() {
        let id = "b".repeat(32);
        let auth = "y0_mocked-access";
        let upload = "https://uploader42o.disk.yandex.net/upload-target?part=2&v=1";
        let req = |s| Request::Upload(s, Path::new("upload.mp4")).config(&id, auth);
        assert!(req(upload).unwrap().contains(upload));
        assert!(!req(upload).unwrap().contains(auth));
        for url in [
            "http://uploader.disk.yandex.net/f",
            "https://uploader.disk.yandex.net@localhost/u",
            "https://uploader.disk.yandex.net/a\nnext",
            "https://uploader.disk.yandex.net.other/1",
            "https://evil.example/2",
            "https://uploader.disk.yandex.net/a\"",
        ] {
            assert!(req(url).is_err());
        }
        assert!(Request::Link.config(&id, "invalid\r\nheader").is_err());
        assert!(Request::Trash.config("../../file", auth).is_err());
        let folder = Request::Folder.config(&id, auth).unwrap();
        assert!(folder.contains("app%3A%2F&fields=resource_id") && !folder.contains(&id));
        let api = Request::Trash.config(&id, auth).unwrap();
        assert!(
            api.contains("permanently=false")
                && api.contains("app%3A%2Fframe-vot-")
                && api.contains(auth)
        );
    }
}
