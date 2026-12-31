use super::{Progress, tools::Tools};
use local_video_library::locale::tr;
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: u64 = 16 * 1024 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(120);

pub(super) fn valid_link(value: &str) -> bool {
    if value.len() > 4096
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return false;
    }
    let Some((host, rest)) = value
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    if rest.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }
    let tld = host.rsplit('.').next().unwrap_or("");
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && ![
            "local",
            "internal",
            "localhost",
            "lan",
            "home",
            "arpa",
            "invalid",
            "test",
        ]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(tld))
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

const PROGRESS: &str = "download:FRAME %(progress.filename)s %(progress.downloaded_bytes)s %(progress.total_bytes,progress.total_bytes_estimate)s";

const FORMATS: &str = r#"bv*[protocol~="^(https|http_dash_segments|m3u8_native)$"],ba[protocol~="^(https|http_dash_segments|m3u8_native)$"]"#;

fn command(tools: &Tools, dir: &Path) -> Command {
    let mut cmd = Command::new(&tools.yt);
    cmd.current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A user config could enable exec hooks, browser cookies, plugins or
    // different output templates. Use only native downloaders, never PATH ffmpeg.
    cmd.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-remote-components",
        "--no-js-runtimes",
        "--js-runtimes",
    ])
    .arg(format!("deno:{}", tools.deno.display()))
    .args([
        "--no-cookies",
        "--no-cookies-from-browser",
        "--no-cache-dir",
        "--no-playlist",
        "--playlist-items",
        "1",
        "--no-write-playlist-metafiles",
        "--no-overwrites",
        "--no-continue",
        "--no-simulate",
        "--fixup",
        "never",
        "--ffmpeg-location",
        "./no-ffmpeg",
        "--use-extractors",
        "default,-generic",
        "--no-warnings",
        "--quiet",
        "--progress",
        "--newline",
        "--progress-delta",
        "0.4",
        "--progress-template",
        PROGRESS,
        "--print-to-file",
        "before_dl:%(title).130s",
        "title.txt",
        "--match-filters",
        "!is_live",
        "--abort-on-unavailable-fragments",
        "--socket-timeout",
        "15",
        "--retries",
        "2",
        "--fragment-retries",
        "2",
        "--max-filesize",
        "16G",
        "--format",
        FORMATS,
        "--format-sort",
        "res:1080,vcodec:h264,acodec:aac",
        "-o",
        "part-%(autonumber)01d.bin",
        "--batch-file",
        "-",
    ]);
    cmd.env_remove("PYTHONPATH")
        .env_remove("PYTHONHOME")
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("DENO_DIR", dir.join("deno-cache"))
        .env("DENO_NO_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0).env("PATH", "/usr/bin:/bin");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };
        cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW);
        if let Some(root) = std::env::var_os("SystemRoot") {
            cmd.env("PATH", Path::new(&root).join("System32"));
        }
    }
    cmd
}

#[cfg(unix)]
struct Group(i32);
#[cfg(unix)]
impl Group {
    fn new(child: &Child) -> io::Result<Self> {
        Ok(Self(child.id() as i32))
    }
    fn stop(&self) {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // This is the private process group created above, including Deno.
        unsafe {
            kill(-self.0, 9);
        }
    }
}

#[cfg(windows)]
mod group {
    use super::*;
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use windows_sys::Win32::Foundation::HANDLE;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const std::ffi::c_void, name: *const u16) -> HANDLE;
        fn AssignProcessToJobObject(job: HANDLE, process: HANDLE) -> i32;
        fn TerminateJobObject(job: HANDLE, exit_code: u32) -> i32;
    }
    pub(super) struct Group(OwnedHandle);
    impl Group {
        pub(super) fn new(child: &Child) -> io::Result<Self> {
            // The new unnamed job belongs to this single download.
            unsafe {
                let job = CreateJobObjectW(null(), null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let handle = OwnedHandle::from_raw_handle(job);
                if AssignProcessToJobObject(job, child.as_raw_handle()) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self(handle))
            }
        }
        pub(super) fn stop(&self) {
            unsafe {
                TerminateJobObject(self.0.as_raw_handle(), 1);
            }
        }
    }
}
#[cfg(windows)]
use group::Group;

fn parse(line: &str) -> Option<(bool, u64, i32)> {
    let mut it = line.split_ascii_whitespace();
    if it.next()? != "FRAME" {
        return None;
    }
    let second = match it.next()? {
        "part-1.bin" => false,
        "part-2.bin" => true,
        _ => return None,
    };
    let bytes = it.next()?.parse::<u64>().ok()?;
    let total = it.next()?.parse::<u64>().unwrap_or_default();
    let pct = bytes
        .saturating_mul(100)
        .checked_div(total)
        .map_or(-1, |p| p.min(100) as i32);
    Some((second, bytes, pct))
}

pub(super) fn fetch(tools: &Tools, dir: &Path, url: &str, progress: &Progress) -> io::Result<()> {
    if !valid_link(url) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut child = command(tools, dir).spawn()?;
    let group = Group::new(&child).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
    })?;
    let mut task = || -> io::Result<()> {
        // Keep private links out of process arguments, history, errors and logs.
        writeln!(child.stdin.take().unwrap(), "{url}")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let reader = thread::Builder::new().spawn(move || {
            let mut input = BufReader::new(stdout);
            let mut line = String::new();
            while let Ok(n) = input.by_ref().take(4096).read_line(&mut line) {
                if n == 0 {
                    break;
                }
                if let Some(event) = parse(&line)
                    && tx.send(event).is_err()
                {
                    break;
                }
                line.clear();
            }
        })?;
        let errors = thread::Builder::new().spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.take(65536).read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf);
            let text = text.to_ascii_lowercase();
            if text.contains("sign in")
                || text.contains("logged-in")
                || text.contains("login required")
                || text.contains("private video")
            {
                io::ErrorKind::PermissionDenied
            } else if text.contains("403")
                || text.contains("signature")
                || text.contains("challenge")
                || text.contains("no such option")
            {
                io::ErrorKind::Unsupported
            } else {
                io::ErrorKind::InvalidData
            }
        })?;
        let start = Instant::now();
        let mut last = start;
        let mut shown = None;
        let mut first = 0;
        loop {
            progress.check()?;
            if last.elapsed() > IDLE || start.elapsed() > Duration::from_secs(6 * 3600) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            for (audio, bytes, pct) in rx.try_iter() {
                last = Instant::now();
                if !audio {
                    first = bytes;
                }
                if first.saturating_add(if audio { bytes } else { 0 }) > LIMIT {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                if shown != Some((audio, pct)) {
                    progress.set(
                        if audio {
                            tr("Загрузка звука", "Downloading audio")
                        } else {
                            tr("Загрузка видео", "Downloading video")
                        },
                        pct,
                    );
                    shown = Some((audio, pct));
                }
            }
            if let Some(status) = child.try_wait()? {
                drop(rx);
                let _ = reader.join();
                let problem = errors.join().unwrap_or(io::ErrorKind::InvalidData);
                if !status.success() || !dir.join("part-1.bin").is_file() {
                    return Err(problem.into());
                }
                let mut size = 0u64;
                for name in ["part-1.bin", "part-2.bin"] {
                    if let Ok(meta) = fs::symlink_metadata(dir.join(name)) {
                        size = size.saturating_add(meta.len());
                    }
                }
                if size > LIMIT {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(80));
        }
    };
    let result = task();
    if result.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        group.stop();
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn download_uses_an_isolated_process_and_fixed_outputs() {
        let temp = crate::common::Temp::new();
        let tools = Tools {
            yt: temp.path().join("yt-dlp"),
            deno: temp.path().join("Deno в папке").join("deno"),
            system_yt: true,
        };
        let cmd = command(&tools, temp.path());
        assert_eq!(cmd.get_program(), tools.yt.as_os_str());
        assert_eq!(cmd.get_current_dir(), Some(temp.path()));
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        for flag in [
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-remote-components",
            "--no-cookies-from-browser",
            "--no-playlist",
            "--no-overwrites",
        ] {
            assert!(args.contains(&flag), "missing {flag}");
        }
        let deno = format!("deno:{}", tools.deno.display());
        for pair in [
            ["--js-runtimes", deno.as_str()],
            ["--batch-file", "-"],
            ["-o", "part-%(autonumber)01d.bin"],
            ["--ffmpeg-location", "./no-ffmpeg"],
        ] {
            assert!(args.windows(2).any(|s| s == pair));
        }
    }

    #[test]
    fn download_link_is_a_single_public_https_page() {
        for value in [
            "https://youtu.be/abcd?si=1",
            "https://www.tiktok.com/@a/video/1",
            "https://vk.com/video-1_2",
            "https://www.instagram.com/reel/123/",
        ] {
            assert!(valid_link(value));
        }
        for value in [
            "-o",
            "file:///tmp/x",
            "http://youtube.com/watch",
            "https://localhost/a",
            "https://0x7f000001/a",
            "https://127.0.0.1/a",
            "https://user@youtube.com/a",
            "https://abc.local/1",
            "https://youtube.com/watch\nhttps://vk.com/1",
            "https://youtube.com\\@foo.com/x",
            "https://[::1]/a",
        ] {
            assert!(!valid_link(value), "{value}");
        }
        assert_eq!(parse("FRAME part-1.bin 58 100"), Some((false, 58, 58)));
        assert_eq!(parse("FRAME part-2.bin 1 NA"), Some((true, 1, -1)));
        assert!(parse("FRAME other 1 4").is_none());
    }
}
