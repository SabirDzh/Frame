mod vot;
pub use vot::AudioTrack;
mod wait;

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
            let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/media-tools");
            let arch = if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x86_64"
            };
            if cfg!(target_os = "macos") && media.join(arch).is_dir() {
                media.join(arch)
            } else {
                media.join(std::env::consts::OS)
            }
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
        "mp4" | "m4v" | "mov" | "3gp" | "3g2" | "qt" | "f4v" => Ok("mov"),
        "mkv" | "webm" => Ok("matroska"),
        "avi" => Ok("avi"),
        "flv" => Ok("flv"),
        "ts" | "m2ts" | "mts" | "m2t" => Ok("mpegts"),
        "wmv" | "asf" => Ok("asf"),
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

// LibVLC 3 exposes the plane layout to vmem, but not the colour matrix.
// Only bypass its RGB converter for unambiguous single-stream SDR inputs.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(crate) enum ColorMatrix {
    Bt601,
    Bt709,
}

#[cfg(target_os = "macos")]
pub(crate) fn color_matrix(video: &Path) -> Option<ColorMatrix> {
    let tools = MediaTools::installed().ok()?;
    let mut probe = command(&tools.ffprobe);
    probe.args(["-v", "error"]);
    input(&mut probe, demuxer(video).ok()?);
    probe
        .args([
            "-select_streams",
            "v",
            "-show_entries",
            "stream=pix_fmt,color_range,color_space,color_transfer",
            "-of",
            "default=nw=1",
        ])
        .arg(video);
    let bytes = run_capped(
        &mut probe,
        "ffprobe",
        Output::Capture(512),
        Instant::now(),
        Duration::from_millis(100),
        &|| false,
    )
    .ok()?;
    let fields = std::str::from_utf8(&bytes).ok()?;
    let mut matrix = None;
    let mut yuv = false;
    let mut limited = false;
    for line in fields.lines() {
        match line {
            "pix_fmt=yuv420p" if !yuv => yuv = true,
            "color_range=tv" | "color_range=unknown" => limited = true,
            "color_space=bt709" => matrix = Some(ColorMatrix::Bt709),
            "color_space=bt470bg" | "color_space=smpte170m" | "color_space=unknown" => {
                matrix = Some(ColorMatrix::Bt601)
            }
            "color_transfer=unknown"
            | "color_transfer=bt709"
            | "color_transfer=smpte170m"
            | "color_transfer=bt470bg" => (),
            _ => return None,
        }
    }
    matrix.filter(|_| yuv && limited)
}

// The packet dump walks the entire container, even without subtitles.
// Probe just the stream headers first, sharing the same overall deadline.
pub(super) fn subtitle_packets(
    tools: &MediaTools,
    video: &Path,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    tools.validate()?;
    let start = Instant::now();
    let format = demuxer(video)?;
    // A clip fitting in the initial AVIO buffer has already been read.
    // Avoid starting a second process for those tiny inputs.
    if video.metadata()?.len() > 32 * 1024 {
        let mut streams = command(&tools.ffprobe);
        streams.args(["-v", "error"]);
        input(&mut streams, format);
        // Matroska declares its track codecs in the header. Stream analysis
        // would otherwise decode video frames before listing those tracks.
        if format == "matroska" {
            streams.arg("-nofind_stream_info");
        }
        streams
            .args([
                "-select_streams",
                "s",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "default=nw=1:nk=1",
            ])
            .arg(video);
        let names = run_capped(
            &mut streams,
            "ffprobe",
            Output::Capture(4096),
            start,
            tools.timeout,
            cancel,
        )?;
        if !String::from_utf8_lossy(&names)
            .lines()
            .any(super::subtitles::text_codec)
        {
            return Ok(None);
        }
    }
    let mut probe = command(&tools.ffprobe);
    probe.args(["-v", "error"]);
    input(&mut probe, format);
    probe.args(["-select_streams","s","-show_packets","-show_data","-show_streams",
        "-show_entries","stream=index,codec_name:stream_tags=language:packet=stream_index,pts_time,duration_time,data:format=start_time",
        "-of","json"]).args([video]);
    run_capped(
        &mut probe,
        "ffprobe",
        Output::Capture(24 * 1024 * 1024),
        start,
        tools.timeout,
        cancel,
    )
    .map(Some)
}

enum Output<'a> {
    Capture(usize),
    Discard,
    Download(&'a Path),
}

// Bundled FFmpeg only supports the file protocol. Observe the private
// attempt's output without opening it for writing or following links.
fn download_size(path: &Path) -> io::Result<u64> {
    #[cfg(target_os = "macos")]
    let metadata = path.symlink_metadata();
    #[cfg(windows)]
    let metadata = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        // Directory entries can report stale sizes while a writer is open.
        fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .and_then(|file| file.metadata())
    };
    match metadata {
        Ok(meta) if meta.is_file() && !crate::volume::is_link(&meta) => Ok(meta.len()),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn run_capped(
    cmd: &mut Command,
    tool: &str,
    output: Output<'_>,
    start: Instant,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<u8>> {
    check(start, timeout, cancel)?;
    cmd.stdout(if matches!(output, Output::Capture(_)) {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd
        .spawn()
        .map_err(|error| io::Error::other(LaunchError(format!("{tool}: {error}"))))?;
    let reader = if let Output::Capture(limit) = output {
        let stream = child.stdout.take().unwrap();
        Some(
            thread::Builder::new()
                .spawn(move || {
                    let mut result = Vec::new();
                    stream.take(limit as u64 + 1).read_to_end(&mut result)?;
                    if result.len() > limit {
                        return Err(io::Error::other("Media tool output limit"));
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
    let mut last_progress = start;
    let mut sampled = start;
    let mut size = 0;
    let mut remaining = || {
        if let Output::Download(path) = output
            && (sampled.elapsed() >= Duration::from_millis(250).min(timeout / 4)
                || last_progress.elapsed() >= timeout)
        {
            let current = download_size(path)?;
            sampled = Instant::now();
            if current > size {
                last_progress = sampled;
                size = current;
            }
        }
        check(last_progress, timeout, cancel)?;
        Ok(timeout.saturating_sub(last_progress.elapsed()))
    };
    let status = wait::wait_for_exit(&mut child, &mut remaining)
        .and_then(|status| remaining().map(|_| status))
        .inspect_err(|_| {
            // Reap the child even when cancellation races with a natural exit.
            let _ = child.kill();
            let _ = child.wait();
        });
    let captured = reader
        .map(|reader| {
            reader
                .join()
                .map_err(|_| io::Error::other("Reading media tool output failed"))?
        })
        .transpose();
    let status = status?;
    let captured = captured?;
    if !status.success() {
        return Err(io::Error::other(format!("{tool}: {status}")));
    }
    Ok(captured.unwrap_or_default())
}

struct Staging(PathBuf);
fn staging_directory(parent: &Path) -> io::Result<PathBuf> {
    static ID: AtomicU64 = AtomicU64::new(0);
    for _ in 0..128 {
        let path = parent.join(format!(
            ".frame-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("Cannot allocate a staging directory"))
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
            "-select_streams",
            "V:0",
            "-show_entries",
            "stream=codec_name:format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .args([video]);
    let raw = run_capped(
        &mut probe,
        "ffprobe",
        Output::Capture(256),
        start,
        tools.timeout,
        cancel,
    )?;
    let info = std::str::from_utf8(&raw).unwrap_or_default();
    let seconds = info
        .lines()
        .last()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0 && *s < i64::MAX as f64 / 1000.0)
        .ok_or_else(|| io::Error::other("ffprobe: invalid duration"))?;
    // At exactly one second, seeking to 1.0 lands at EOF.
    let seek = if seconds <= 1.0 { "0" } else { "1" };
    let parent = output
        .parent()
        .ok_or_else(|| io::Error::other("No cache directory"))?;
    let staging = Staging(staging_directory(parent)?);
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
            // Preserve full width. Only the center of a portrait cover is
            // visible in the 16:9 catalog and the slightly taller 88x50 queue.
            "scale=320:-2,crop=w=iw:h='if(gt(ih,iw),iw*3/5,ih)':exact=1",
            "-threads:v",
            "1",
            "-q:v",
            "4",
            "-update",
            "1",
            "-y",
        ])
        .args([&frame]);
    #[cfg(target_os = "macos")]
    let native = if format == "mov" && info.lines().next() == Some("av1") {
        check(start, tools.timeout, cancel)?;
        crate::player::native_cover(video)
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let native: Option<Vec<u8>> = None;
    if let Some(bytes) = native {
        use std::io::Write;
        fs::File::create_new(&frame)?.write_all(&bytes)?;
    } else {
        run_capped(
            &mut ffmpeg,
            "ffmpeg",
            Output::Discard,
            start,
            tools.timeout,
            cancel,
        )?;
    }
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

/// Import only fixed, local streams. Never pass a network URL or remote
/// metadata as an ffmpeg argument, even when yt-dlp returns separate audio.
pub fn prepare_download(
    tools: &MediaTools,
    dir: &Path,
    cancel: &dyn Fn() -> bool,
) -> io::Result<PathBuf> {
    tools.validate()?;
    let dir = crate::volume::local_directory(dir)?;
    let video = dir.join("part-1.bin");
    let audio = dir.join("part-2.bin");
    let start = Instant::now();
    let probe = |path: &Path, start: Instant| -> io::Result<(&'static str, String)> {
        crate::config::check_output(path)?;
        let mut header = [0; 12];
        fs::File::open(path)?.read_exact(&mut header)?;
        let format = if header.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            "matroska"
        } else if header[0] == 0x47 {
            "mpegts"
        } else if matches!(
            &header[4..8],
            b"ftyp" | b"styp" | b"moov" | b"mdat" | b"free"
        ) {
            "mov"
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let mut cmd = command(&tools.ffprobe);
        cmd.args(["-v", "error"]);
        input(&mut cmd, format);
        cmd.args([
            "-show_entries",
            "stream=codec_name,codec_type",
            "-of",
            "csv=p=0",
        ])
        .args([path]);
        let raw = run_capped(
            &mut cmd,
            "ffprobe",
            Output::Capture(4096),
            start,
            tools.timeout,
            cancel,
        )?;
        Ok((format, String::from_utf8_lossy(&raw).into_owned()))
    };
    let (container, codecs) = probe(&video, start)?;
    let video_codec = codecs
        .lines()
        .find_map(|s| s.strip_suffix(",video"))
        .ok_or(io::ErrorKind::InvalidData)?;
    let sound = if audio.try_exists()? {
        Some(probe(&audio, start)?)
    } else {
        None
    };
    let audio_codec = sound
        .as_ref()
        .map_or(&codecs, |(_, s)| s)
        .lines()
        .find_map(|s| s.strip_suffix(",audio"));
    if sound.is_some() && audio_codec.is_none() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mp4 = matches!(video_codec, "h264" | "hevc" | "mpeg4" | "av1")
        && matches!(audio_codec, None | Some("aac" | "mp3" | "alac"));
    // A retry gets a fresh directory. Only its own partial file can be
    // removed if the player interrupts FFmpeg. Scratch owns the final output.
    let attempt = staging_directory(&dir)?;
    let dest = attempt.join(if mp4 { "ready.mp4" } else { "ready.mkv" });
    let mut cmd = command(&tools.ffmpeg);
    cmd.args(["-nostdin", "-v", "error", "-n", "-xerror"]);
    input(&mut cmd, container);
    cmd.args(["-i"]).args([&video]);
    if let Some((format, _)) = &sound {
        input(&mut cmd, format);
        cmd.args(["-i"]).args([&audio]);
    }
    cmd.args([
        "-map",
        "0:v:0",
        "-map",
        if sound.is_some() { "1:a:0" } else { "0:a:0?" },
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-threads",
        "1",
        "-c",
        "copy",
    ])
    .args([&dest]);
    // Large remuxes may legitimately outlast a probe. Only new output bytes
    // renew the copy deadline. Verification gets a fresh fixed deadline.
    run_capped(
        &mut cmd,
        "ffmpeg",
        Output::Download(&dest),
        Instant::now(),
        tools.timeout,
        cancel,
    )
    .and_then(|_| probe(&dest, Instant::now()))
    .and_then(|(_, actual)| {
        if !actual.contains(",video") || (audio_codec.is_some() && !actual.contains(",audio")) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })
    .inspect_err(|_| {
        let _ = fs::remove_file(&dest);
        let _ = fs::remove_dir(&attempt);
    })?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> MediaTools {
        std::env::var_os("LVL_TEST_TOOLS")
            .map(|dir| MediaTools::from_directory(Path::new(&dir)))
            .unwrap_or_else(|| MediaTools::installed().unwrap())
    }

    #[test]
    fn text_tracks_probe_skips_packet_dump_and_preserves_sidecars() {
        let tools = tools();
        let dir = crate::common::Temp::new();
        let video = dir.path().join("clip.mp4");
        fs::write(&video, include_bytes!("../../tests/fixtures/tones.mp4")).unwrap();
        fs::write(
            dir.path().join("clip.srt"),
            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
        )
        .unwrap();
        assert!(
            subtitle_packets(&tools, &video, &|| false)
                .unwrap()
                .is_none()
        );
        let read = |cancelled| {
            crate::scanner::subtitles::read(&tools, dir.path(), "clip.mp4", &|| cancelled)
        };
        let tracks = read(false).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].cues[0].text, "Hello");
        assert_eq!(read(true).unwrap_err().kind(), io::ErrorKind::Interrupted);
        let mkv = dir.path().join("subs.mkv");
        fs::write(&mkv, include_bytes!("../../tests/fixtures/words.mkv")).unwrap();
        // Cover both the single-process path and the Matroska header probe.
        for len in [None, Some(65536)] {
            if let Some(size) = len {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&mkv)
                    .unwrap()
                    .set_len(size)
                    .unwrap();
            }
            let tracks =
                crate::scanner::subtitles::read(&tools, dir.path(), "subs.mkv", &|| false).unwrap();
            assert_eq!(tracks.len(), 2);
        }
    }

    #[test]
    fn real_media_short_long_portrait_cover_keeps_full_width() {
        let tools = tools();
        let dir = crate::common::Temp::new();
        let video = dir.path().join("portrait.mp4");
        let output = dir.path().join("1.jpg");
        let generated = command(&tools.ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=180x320:rate=1:duration=1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-n",
            ])
            .arg(&video)
            .status()
            .unwrap();
        assert!(generated.success());
        extract(&tools, &video, &output, &|| false).unwrap();
        let jpg = fs::read(output).unwrap();
        let size = slint::Image::load_from_data(&jpg, Some("jpg"))
            .unwrap()
            .size();
        assert_eq!((size.width, size.height), (320, 192));
    }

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
        let err = run_capped(
            &mut child,
            "test",
            Output::Discard,
            start,
            Duration::from_millis(350),
            &|| false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));

        let start = Instant::now();
        let err = run_capped(
            &mut child,
            "test",
            Output::Capture(4096),
            start,
            Duration::from_secs(10),
            &|| start.elapsed() >= Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn download_progress_renews_only_while_the_output_grows() {
        // Simulate a remux with an open file handle. Rewriting the header
        // without growing the output must not keep a stalled copy alive.
        if let Ok(mode) = std::env::var("LVL_TEST_COPY_CHILD") {
            let file = fs::File::create_new("out.mp4").unwrap();
            for n in 1..=10 {
                file.set_len(if mode == "growing" { n } else { 1 }).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            return;
        }
        let copy = |mode: &str| {
            let dir = crate::common::Temp::new();
            let mut cmd = command(&std::env::current_exe().unwrap());
            cmd.current_dir(dir.path())
                .args([
                    "--exact",
                    "scanner::media_tools::tests::download_progress_renews_only_while_the_output_grows",
                ])
                .env("LVL_TEST_COPY_CHILD", mode);
            let path = dir.path().join("out.mp4");
            run_capped(
                &mut cmd,
                "test",
                Output::Download(&path),
                Instant::now(),
                Duration::from_millis(600),
                &|| false,
            )?;
            Ok::<_, io::Error>(fs::metadata(path)?.len())
        };
        assert_eq!(copy("growing").unwrap(), 10);
        assert_eq!(copy("stalled").unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
