use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

pub type MediaToolError = io::Error;

// A process that could not start has not read the file. Keep its failure
// distinct from the exit status of a decoder that rejected a container.
#[derive(Debug)]
struct LaunchError(String);

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LaunchError {}

pub(super) fn launch_failed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<LaunchError>())
}

#[derive(Clone, Debug)]
pub struct MediaTools {
    pub ffprobe: PathBuf,
    pub ffmpeg: PathBuf,
    pub timeout: Duration,
}
impl MediaTools {
    /// Resolve only bundled tools. Do not search PATH or the directory containing the videos.
    pub fn installed() -> io::Result<Self> {
        let exe = std::env::current_exe()?;
        let bin = exe
            .parent()
            .ok_or_else(|| io::Error::other("Missing executable directory"))?;
        #[cfg(target_os = "macos")]
        let dir = bin
            .parent()
            .ok_or_else(|| io::Error::other("Missing bundle directory"))?
            .join("Helpers");
        #[cfg(windows)]
        let dir = bin.join("tools");
        #[cfg(debug_assertions)]
        let dir = if dir.exists() {
            dir
        } else {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/media-tools")
                .join(std::env::consts::OS)
        };
        let tools = Self::from_directory(&dir);
        tools.validate()?;
        Ok(tools)
    }

    pub fn from_directory(dir: &Path) -> Self {
        let suffix = std::env::consts::EXE_SUFFIX;
        Self {
            ffprobe: dir.join(format!("ffprobe{suffix}")),
            ffmpeg: dir.join(format!("ffmpeg{suffix}")),
            timeout: Duration::from_secs(15),
        }
    }
    pub(super) fn validate(&self) -> io::Result<()> {
        for tool in [&self.ffmpeg, &self.ffprobe] {
            // Validate the containing directory too. An unpacked bundle may
            // otherwise redirect both regular files through a single link.
            crate::volume::local_directory(
                tool.parent()
                    .ok_or_else(|| io::Error::other("Missing tool directory"))?,
            )?;
            #[cfg(windows)]
            if tool
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("exe"))
            {
                return Err(io::Error::other("Expected a native Windows executable"));
            }
            let metadata = tool.symlink_metadata()?;
            if !metadata.is_file() || crate::volume::is_link(&metadata) {
                return Err(io::Error::other(
                    "Expected an installed local FFmpeg executable",
                ));
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct MediaInfo {
    pub duration_ms: i64,
}

pub fn extract_metadata_and_thumb(
    ffprobe_bin: &Path,
    ffmpeg_bin: &Path,
    video_path: &Path,
    thumb_out: &Path,
    timeout: Duration,
) -> Result<MediaInfo, MediaToolError> {
    let tools = MediaTools {
        ffprobe: ffprobe_bin.to_owned(),
        ffmpeg: ffmpeg_bin.to_owned(),
        timeout,
    };
    tools.validate()?;
    extract(&tools, video_path, thumb_out, &|| false)
}

fn demuxer(path: &Path) -> io::Result<&'static str> {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" | "mov" => Ok("mov"),
        "mkv" | "webm" => Ok("matroska"),
        "avi" => Ok("avi"),
        "flv" => Ok("flv"),
        "ts" => Ok("mpegts"),
        "wmv" => Ok("asf"),
        _ => Err(io::Error::other("Unsupported container")),
    }
}

fn input(cmd: &mut Command, format: &str) {
    // Constrain the demuxer too. The file protocol by itself would still allow local playlists.
    cmd.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,asf,flv,mpegts",
        "-f",
        format,
        "-threads",
        "1",
    ]);
    if format == "mov" {
        cmd.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
    }
}

fn command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.stdin(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("FFREPORT");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe extern "C" {
            fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        }
        // No allocation or locks between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if setpriority(0, 0, 10) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
    }
    cmd
}

fn check(start: Instant, timeout: Duration, cancel: &dyn Fn() -> bool) -> io::Result<()> {
    if cancel() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Indexing interrupted",
        ));
    }
    if start.elapsed() >= timeout {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "Media timeout"));
    }
    Ok(())
}

// A packet listing may exceed the capacity of an OS pipe. Drain stdout while
// the parent enforces the same timeout and cancellation as thumbnail jobs.
pub(super) fn subtitle_packets(
    tools: &MediaTools,
    video: &Path,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    tools.validate()?;
    let mut probe = command(&tools.ffprobe);
    probe.args(["-v", "error"]);
    input(&mut probe, demuxer(video)?);
    probe.args(["-select_streams","s","-show_packets","-show_data","-show_streams",
        "-show_entries","stream=index,codec_name:stream_tags=language:packet=stream_index,pts_time,duration_time,data:format=start_time",
        "-of","json"]).args([video]);
    run_capped(
        &mut probe,
        "ffprobe",
        24 * 1024 * 1024,
        Instant::now(),
        tools.timeout,
        cancel,
    )
}

fn run(
    cmd: &mut Command,
    tool: &str,
    capture: bool,
    start: Instant,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    run_capped(
        cmd,
        tool,
        if capture { 256 } else { 0 },
        start,
        timeout,
        cancel,
    )
}

fn run_capped(
    cmd: &mut Command,
    tool: &str,
    limit: usize,
    start: Instant,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    check(start, timeout, cancel)?;
    cmd.stdout(if limit > 0 {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd
        .spawn()
        .map_err(|error| io::Error::other(LaunchError(format!("{tool}: {error}"))))?;
    let reader = if limit > 256 {
        let stream = child.stdout.take().unwrap();
        Some(
            thread::Builder::new()
                .spawn(move || {
                    let mut result = Vec::new();
                    stream.take(limit as u64 + 1).read_to_end(&mut result)?;
                    if result.len() > limit {
                        return Err(io::Error::other("Subtitle limit"));
                    }
                    Ok(result)
                })
                .inspect_err(|_| {
                    let _ = child.kill();
                    let _ = child.wait();
                })?,
        )
    } else {
        None
    };
    // Short local probes often finish before one 15 ms poll. Back off for
    // longer decodes while retaining the same cancellation latency and deadline.
    let mut poll_ms = 4;
    let status = loop {
        match check(start, timeout, cancel).and_then(|_| child.try_wait()) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                thread::sleep(
                    Duration::from_millis(poll_ms).min(timeout.saturating_sub(start.elapsed())),
                );
                poll_ms = (poll_ms + 3).min(15);
            }
            Err(error) => {
                // Always reap the child, including the race where it has just finished on its own.
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    let captured = reader
        .map(|reader| {
            reader
                .join()
                .map_err(|_| io::Error::other("Reading subtitles failed"))?
        })
        .transpose()?;
    if !status.success() {
        return Err(io::Error::other(format!("{tool}: {status}")));
    }
    let mut result = captured.unwrap_or_default();
    if let Some(stream) = child.stdout.take() {
        stream.take(256).read_to_end(&mut result)?;
    }
    Ok(result)
}

struct Staging(PathBuf);
impl Staging {
    fn new(parent: &Path) -> io::Result<Self> {
        static ID: AtomicU64 = AtomicU64::new(0);
        for _ in 0..128 {
            let path = parent.join(format!(
                ".frame-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other(
            "Cannot allocate a thumbnail staging directory",
        ))
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("frame.jpg"));
        let _ = fs::remove_dir(&self.0);
    }
}

pub(super) fn extract(
    tools: &MediaTools,
    video: &Path,
    output: &Path,
    cancel: &dyn Fn() -> bool,
) -> io::Result<MediaInfo> {
    use crate::volume::{check_local_path, is_link};
    let start = Instant::now();
    check_local_path(video)?;
    check_local_path(output)?;
    let source = video.symlink_metadata()?;
    if !source.is_file() || is_link(&source) || output.extension().is_none_or(|e| e != "jpg") {
        return Err(io::Error::other(
            "Expected a regular video and a JPEG cache path",
        ));
    }
    let format = demuxer(video)?;
    let mut probe = command(&tools.ffprobe);
    probe.args(["-v", "error"]);
    input(&mut probe, format);
    probe
        .args([
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .args([video]);
    let raw = run(&mut probe, "ffprobe", true, start, tools.timeout, cancel)?;
    let seconds = std::str::from_utf8(&raw)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0 && *s < i64::MAX as f64 / 1000.0)
        .ok_or_else(|| io::Error::other("ffprobe: invalid duration"))?;
    // At exactly one second, seeking to 1.0 lands at EOF.
    let seek = if seconds <= 1.0 { "0" } else { "1" };
    let parent = output
        .parent()
        .ok_or_else(|| io::Error::other("No cache directory"))?;
    let staging = Staging::new(parent)?;
    let frame = staging.0.join("frame.jpg");
    let mut ffmpeg = command(&tools.ffmpeg);
    ffmpeg.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-filter_threads",
        "1",
    ]);
    input(&mut ffmpeg, format);
    ffmpeg
        .args(["-ss", seek, "-i"])
        .args([video])
        .args([
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=320:-2",
            "-threads:v",
            "1",
            "-q:v",
            "4",
            "-update",
            "1",
            "-y",
        ])
        .args([&frame]);
    run(&mut ffmpeg, "ffmpeg", false, start, tools.timeout, cancel)?;
    check(start, tools.timeout, cancel)?;
    let mut header = [0; 2];
    fs::File::open(&frame)?.read_exact(&mut header)?;
    if header != [0xff, 0xd8] {
        return Err(io::Error::other("ffmpeg: invalid JPEG"));
    }
    // FFmpeg never truncates an existing path. Only publish the completed frame.
    fs::rename(&frame, output)?;
    Ok(MediaInfo {
        duration_ms: (seconds * 1000.0).round() as i64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deadline_kills_and_reaps_a_hung_process() {
        // Reinvoke only this test in a child to simulate a tool that never finishes.
        if std::env::var_os("LVL_TEST_SLEEP_CHILD").is_some() {
            thread::sleep(Duration::from_secs(30));
            return;
        }
        let mut child = command(&std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "scanner::media_tools::tests::deadline_kills_and_reaps_a_hung_process",
            ])
            .env("LVL_TEST_SLEEP_CHILD", "1");
        let start = Instant::now();
        let err = run(
            &mut child,
            "test",
            false,
            start,
            Duration::from_millis(350),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
