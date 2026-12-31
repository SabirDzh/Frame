#[cfg(test)]
mod audio_tests;
#[cfg(target_os = "macos")]
mod av_tracks;
mod frames;
#[cfg(target_os = "macos")]
mod video_toolbox;
#[cfg(target_os = "macos")]
pub(crate) use video_toolbox::cover as native_cover;
mod vlc_ffi;
mod voice;
pub use voice::VoiceSource;

use crate::locale::tr;
use crate::{scanner, volume};
pub use frames::{Delivery, Frame};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    ptr,
};
use vlc_ffi as ffi;
#[cfg(target_os = "macos")]
pub use vlc_ffi::prepare_playback;

pub const RATES: [f32; 12] = [
    0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0,
];
pub const NORMAL_RATE: i32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: i32,
    pub name: String,
}

pub struct Chapter {
    pub start_ms: i64,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Opening,
    Playing,
    Paused,
    Ended,
    Failed,
}

struct Software {
    instance: *mut ffi::Instance,
    player: *mut ffi::Player,
    has_media: bool,
    size_known: std::cell::Cell<bool>,
}

pub struct VlcPlayer {
    api: &'static ffi::Api,
    software: Option<Software>,
    transport_duration: Option<i64>,
    #[cfg(target_os = "macos")]
    hardware: Option<video_toolbox::Hardware>,
    output: Output,
    #[cfg(target_os = "macos")]
    mix: av_tracks::Mix,
    // Address passed to VLC must remain stable if VlcPlayer moves.
    mailbox: Box<frames::Mailbox>,
}

fn invalid() -> io::Error {
    io::Error::other("Файл недоступен или его формат не поддерживается")
}

pub fn resolve_video(root: &Path, rel_path: &str) -> io::Result<PathBuf> {
    volume::check_local_path(root)?;
    let root = root.canonicalize()?;
    Ok(scanner::source_file(&root, rel_path)?.0)
}

/// A selected local file, not just its name. Keep the read-only handle alive
/// so an unlinked file's native identifier cannot be recycled during a job.
#[derive(Clone, Debug)]
pub struct FileIdentity {
    _handle: std::sync::Arc<File>,
    stamp: (u64, u128, u64, i128, i128),
}

impl PartialEq for FileIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp
    }
}
impl Eq for FileIdentity {}

impl FileIdentity {
    pub fn read(path: &Path) -> io::Result<Self> {
        volume::check_local_path(path)?;
        if path.canonicalize()? != path {
            return Err(invalid());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // O_NOFOLLOW_ANY | O_NONBLOCK: do not follow a replaced path
            // component or block on a FIFO masquerading as a file.
            options.custom_flags(0x20000000 | 0x4);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let handle = options.open(path)?;
        let metadata = handle.metadata()?;
        if !metadata.is_file() || volume::is_link(&metadata) || path.canonicalize()? != path {
            return Err(invalid());
        }
        let mtime = match metadata.modified()?.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        #[cfg(unix)]
        let (device, id, changed) = {
            use std::os::unix::fs::MetadataExt;
            (
                metadata.dev(),
                u128::from(metadata.ino()),
                i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
            )
        };
        #[cfg(windows)]
        let (device, id, changed) = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo,
                FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            };
            let mut basic = FILE_BASIC_INFO::default();
            let mut native = FILE_ID_INFO::default();
            let raw = handle.as_raw_handle();
            // The buffers are correctly sized for Windows' corresponding information classes.
            if unsafe {
                GetFileInformationByHandleEx(
                    raw,
                    FileBasicInfo,
                    (&mut basic as *mut FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if unsafe {
                GetFileInformationByHandleEx(
                    raw,
                    FileIdInfo,
                    (&mut native as *mut FILE_ID_INFO).cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                )
            } != 0
            {
                (
                    native.VolumeSerialNumber,
                    u128::from_le_bytes(native.FileId.Identifier),
                    i128::from(basic.ChangeTime),
                )
            } else {
                // Older local filesystems may not expose the 128-bit file ID.
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                if unsafe { GetFileInformationByHandle(raw, &mut info) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                (
                    u64::from(info.dwVolumeSerialNumber),
                    (u128::from(info.nFileIndexHigh) << 32) | u128::from(info.nFileIndexLow),
                    i128::from(basic.ChangeTime),
                )
            }
        };
        Ok(Self {
            _handle: std::sync::Arc::new(handle),
            stamp: (device, id, metadata.len(), mtime, changed),
        })
    }

    pub fn matches(&self, path: &Path) -> io::Result<bool> {
        Ok(*self == Self::read(path)?)
    }

    pub fn matches_catalog(&self, size: i64, mtime_ns: i64) -> bool {
        u64::try_from(size) == Ok(self.stamp.2) && i128::from(mtime_ns) == self.stamp.3
    }

    pub fn cache_key(&self) -> String {
        let (device, id, size, mtime, changed) = self.stamp;
        format!("file-v1:{device}:{id}:{size}:{mtime}:{changed}")
    }

    #[cfg(target_os = "macos")]
    pub fn duplicate_handle(&self) -> io::Result<File> {
        self._handle.try_clone()
    }
}

fn file_uri(path: &Path) -> io::Result<CString> {
    let s = path.to_str().ok_or_else(invalid)?;
    let mut uri = String::from("file://");
    // vlc_uri2path removes one leading slash on Windows. Keep the UTF-16
    // extended path prefix encoded so '?' cannot begin a URI query.
    #[cfg(windows)]
    uri.push('/');
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/:".contains(&b) {
            uri.push(b as char)
        } else {
            const HEX: &[u8] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(HEX[(b >> 4) as usize] as char);
            uri.push(HEX[(b & 15) as usize] as char);
        }
    }
    Ok(CString::new(uri)?)
}

/// Accept only the specified local containers. Never let a renamed playlist
/// choose its own demuxer. The runtime has no playlist or network plugins.
fn input(path: &Path) -> io::Result<(CString, &'static CStr)> {
    volume::check_local_path(path)?;
    if !path.is_absolute() || path.canonicalize()? != path || !path.is_file() {
        return Err(invalid());
    }
    let mut header = [0u8; 564];
    let mut file = File::open(path)?;
    let n = file.read(&mut header)?;
    let h = &header[..n];
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?
        .to_ascii_lowercase();
    let demux = match ext.as_str() {
        "mp4" | "m4v" | "mov" | "3gp" | "3g2" | "qt" | "f4v"
            if matches!(
                h.get(4..8),
                Some(
                    b"ftyp"
                        | b"moov"
                        | b"mdat"
                        | b"free"
                        | b"wide"
                        | b"skip"
                        | b"styp"
                        | b"pnot"
                        | b"uuid"
                )
            ) =>
        {
            c":demux=mp4"
        }
        "mkv" | "webm" if h.starts_with(b"\x1a\x45\xdf\xa3") => c":demux=mkv",
        "avi" if h.starts_with(b"RIFF") && h.get(8..12) == Some(b"AVI ") => c":demux=avi",
        "wmv" | "asf"
            if h.starts_with(
                b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c",
            ) =>
        {
            c":demux=asf"
        }
        "ts" | "m2ts" | "mts" | "m2t"
            if [(0, 188), (4, 192), (0, 204)]
                .into_iter()
                .any(|(i, stride)| (0..3).all(|n| h.get(i + stride * n) == Some(&0x47))) =>
        {
            c":demux=ts"
        }
        "flv" if h.starts_with(b"FLV\x01") => c":demux=avformat",
        _ => return Err(invalid()),
    };
    Ok((file_uri(path)?, demux))
}

/// Validated input for one playback request. A probe that finishes late
/// can affect neither the next file nor the format already owned by VLC.
pub struct PreparedMedia {
    uri: CString,
    demux: &'static CStr,
    transport_duration: Option<i64>,
    #[cfg(target_os = "macos")]
    matrix: Option<frames::Matrix>,
    #[cfg(target_os = "macos")]
    path: PathBuf,
}

impl PreparedMedia {
    pub fn local(path: &Path) -> io::Result<Self> {
        let (uri, demux) = input(path)?;
        Ok(Self {
            uri,
            demux,
            transport_duration: None,
            #[cfg(target_os = "macos")]
            matrix: None,
            #[cfg(target_os = "macos")]
            path: path.to_owned(),
        })
    }

    /// VLC estimates transport duration from the bitrate and packet size.
    /// Use the timestamps already read by the catalog, including M2TS prefixes.
    pub fn with_catalog_duration(mut self, ms: Option<i64>) -> Self {
        if self.demux == c":demux=ts" {
            self.transport_duration = ms.filter(|&duration| duration > 0);
        }
        self
    }

    /// Probe concurrently with player creation. Neither the library nor
    /// the video callback waits for ffprobe. Slow inputs keep VLC's RV32.
    pub fn prepare(path: &Path) -> io::Result<Self> {
        let media = Self::local(path)?;
        #[cfg(target_os = "macos")]
        let media = {
            let mut media = media;
            media.matrix = Some(frames::Matrix::default());
            if media.demux != c":demux=mp4" {
                media.probe_color();
            }
            media
        };
        Ok(media)
    }

    #[cfg(target_os = "macos")]
    fn probe_color(&self) {
        let Some(matrix) = self.matrix.clone() else {
            return;
        };
        let path = self.path.clone();
        let _ = std::thread::Builder::new()
            .name("video-color".into())
            .spawn(move || {
                if let Some(value) = scanner::media_tools::color_matrix(&path) {
                    let _ = matrix.set(value);
                }
            });
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Output {
    Player,
    Sampler,
    Card,
    Voice,
}

impl VlcPlayer {
    pub fn new() -> io::Result<Self> {
        Self::create(Output::Player)
    }

    pub fn new_preview() -> io::Result<Self> {
        Self::create(Output::Sampler)
    }

    pub fn new_card_preview() -> io::Result<Self> {
        Self::create(Output::Card)
    }

    fn create(output: Output) -> io::Result<Self> {
        let this = Self {
            api: ffi::api()?,
            software: None,
            transport_duration: None,
            #[cfg(target_os = "macos")]
            hardware: None,
            #[cfg(target_os = "macos")]
            mix: av_tracks::Mix::default(),
            output,
            mailbox: Box::default(),
        };
        #[cfg(windows)]
        let this = {
            let mut player = this;
            player.init_software()?;
            player
        };
        Ok(this)
    }

    // The first VLC audio output can take tens of milliseconds to create.
    // On macOS, allocate the fallback only when a file actually needs it.
    fn init_software(&mut self) -> io::Result<()> {
        if self.software.is_some() {
            return Ok(());
        }
        let output = self.output;
        let preview = output != Output::Player;
        let api = self.api;
        // Never allow format probing to select a playlist or network protocol.
        let mut args = vec![
            #[cfg(windows)]
            c"--aout=directsound",
            c"--ignore-config",
            #[cfg(windows)]
            c"--no-plugins-cache",
            #[cfg(target_os = "macos")]
            if api.cached_plugins {
                c"--plugins-cache"
            } else {
                c"--no-plugins-cache"
            },
            #[cfg(target_os = "macos")]
            if api.cached_plugins {
                c"--no-plugins-scan"
            } else {
                c"--plugins-scan"
            },
            c"--no-metadata-network-access",
            c"--no-auto-preparse",
            c"--no-video-title-show",
            c"--no-sub-autodetect-file",
            // VLC composites text onto the decoded image before Slint sees
            // it. Leave room for the overlaid seek bar on standard video.
            c"--sub-margin=64",
            c"--no-lua",
            c"--no-mkv-preload-local-dir",
            c"--no-mkv-use-ordered-chapters",
            c"--no-mkv-use-chapter-codec",
            if output == Output::Voice {
                c"--avformat-format=mp3"
            } else {
                c"--avformat-format=flv"
            },
            // VLC 3 cancels the video output pool during stop. Keep avcodec's
            // reference frames in its own pool so in-flight decodes can finish
            // before the Slint video callbacks are released.
            c"--no-avcodec-dr",
            c"--no-osd",
            c"--no-playlist-autostart",
            c"--no-input-record-native",
        ];
        if !preview && api.filters.is_some() {
            args.extend([
                c"--compressor-threshold=-22",
                c"--compressor-makeup-gain=5",
                c"--compressor-ratio=3",
                c"--compressor-attack=8",
                c"--compressor-release=220",
            ]);
        }
        match output {
            Output::Voice => args.extend([c"--no-video", c"--no-spu", c"--codec=avcodec"]),
            Output::Player => {
                // VLC 3 runs swscale on the output thread even at native
                // resolution (I420 -> RV32). Bilinear chroma upsampling
                // avoids the expensive bicubic pass in the macOS plug-in.
                #[cfg(target_os = "macos")]
                args.push(c"--swscale-mode=1");
            }
            Output::Sampler => args.extend([c"--no-audio", c"--no-spu", c"--avcodec-threads=1"]),
            // In VLC 3, "none" ends the language preference list before
            // fallback to a default stream. Manual selection stays available.
            Output::Card => args.extend([
                c"--audio-language=none",
                c"--sub-language=none",
                c"--sub-text-scale=125",
                c"--avcodec-threads=1",
            ]),
        }
        let args: Vec<_> = args.into_iter().map(CStr::as_ptr).collect();
        let instance = unsafe { (api.new)(args.len() as i32, args.as_ptr()) };
        if instance.is_null() {
            return Err(io::Error::other("Не удалось запустить LibVLC"));
        }
        let player = unsafe { (api.media_player_new)(instance) };
        if player.is_null() {
            unsafe { (api.release)(instance) };
            return Err(io::Error::other("Не удалось создать плеер"));
        }
        unsafe {
            (api.video_set_callbacks)(
                player,
                frames::lock,
                None,
                frames::display,
                ptr::from_mut(&mut *self.mailbox).cast(),
            );
            (api.video_set_format_callbacks)(
                player,
                if preview {
                    frames::setup_preview
                } else {
                    frames::setup
                },
                frames::cleanup,
            );
        }
        self.software = Some(Software {
            instance,
            player,
            has_media: false,
            size_known: std::cell::Cell::new(false),
        });
        #[cfg(target_os = "macos")]
        {
            if self.mix.volume != 100 {
                unsafe {
                    (api.audio_set_volume)(player, self.mix.volume);
                }
            }
            if self.mix.level || self.mix.voice {
                self.set_audio_effects(self.mix.level, self.mix.voice);
            }
        }
        Ok(())
    }

    pub fn open_file(&mut self, path: &Path, start_pos_ms: i64) -> io::Result<()> {
        // Preview players do their own scaling in VLC and need no colour probe.
        self.open_prepared(PreparedMedia::local(path)?, start_pos_ms)
    }

    pub fn open_prepared(&mut self, source: PreparedMedia, start_pos_ms: i64) -> io::Result<()> {
        self.transport_duration = source.transport_duration;
        // A stopped LibVLC vout or an old hardware reader must never
        // publish into the mailbox for the next file.
        #[cfg(target_os = "macos")]
        if self.hardware.take().is_some() {
            self.mailbox.reset();
        }
        // Stopping a brand-new VLC player would discard its initial volume.
        if let Some(vlc) = &mut self.software
            && vlc.has_media
        {
            unsafe { (self.api.media_player_stop)(vlc.player) };
            vlc.has_media = false;
            self.mailbox.reset();
        }
        #[cfg(target_os = "macos")]
        if source.demux == c":demux=mp4" {
            self.hardware = video_toolbox::Hardware::open(
                &source,
                self.output,
                start_pos_ms,
                &self.mailbox,
                self.mix,
            );
            if self.hardware.is_some() {
                return Ok(());
            }
            source.probe_color();
        }
        self.init_software()?;
        let vlc = self.software.as_mut().expect("initialized above");
        let media = unsafe { (self.api.media_new_location)(vlc.instance, source.uri.as_ptr()) };
        if media.is_null() {
            return Err(invalid());
        }
        // Options are constants or an integer from SQLite. No path, tag or
        // language name is interpolated into a VLC option.
        unsafe {
            (self.api.media_add_option)(media, source.demux.as_ptr());
            if start_pos_ms > 0 {
                let start = CString::new(format!(
                    ":start-time={}.{:03}",
                    start_pos_ms / 1000,
                    start_pos_ms % 1000
                ))
                .unwrap();
                (self.api.media_add_option)(media, start.as_ptr());
            }
            #[cfg(target_os = "macos")]
            self.mailbox.set_probe(source.matrix.unwrap_or_default());
            (self.api.media_player_set_media)(vlc.player, media);
            vlc.has_media = true;
            vlc.size_known.set(false);
            (self.api.media_release)(media);
            if (self.api.media_player_play)(vlc.player) != 0 {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn state(&self) -> State {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.state();
        }
        let Some(vlc) = &self.software else {
            return State::Opening;
        };
        match unsafe { (self.api.media_player_get_state)(vlc.player) } {
            ffi::PLAYING => State::Playing,
            ffi::PAUSED => State::Paused,
            ffi::ENDED => State::Ended,
            ffi::ERROR => State::Failed,
            _ => State::Opening,
        }
    }
    pub fn is_ended(&self) -> bool {
        self.state() == State::Ended
    }
    // VLC vmem can stretch e.g. 640×360 to a negotiated 640×384.
    // Ask VLC for the track size on the consumer thread, never from a
    // vout callback. Handle the already delivered first image just once.
    fn adjust_first_frame(&self, frame: Frame) -> Frame {
        let Some(vlc) = &self.software else {
            return frame;
        };
        if !vlc.has_media || vlc.size_known.get() {
            return frame;
        }
        let (mut width, mut height) = (0, 0);
        // SAFETY: the player is live and both output scalars are writable.
        let ret = unsafe { (self.api.video_get_size)(vlc.player, 0, &mut width, &mut height) };
        if ret != 0 || !frames::valid_size(width, height) {
            return frame;
        }
        vlc.size_known.set(true);
        if self.output != Output::Player {
            (width, height) = frames::preview_size(width, height);
        }
        self.mailbox.set_track_size(width, height, frame)
    }

    pub fn take_frame(&self) -> Option<Frame> {
        self.mailbox
            .take()
            .map(|frame| self.adjust_first_frame(frame))
    }

    /// Register before opening media. The handler runs on a decoder or UI thread.
    /// It must only signal the consumer, never block or call back into VLC.
    pub fn on_frame_ready(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.mailbox.set_wake(std::sync::Arc::new(wake));
    }

    /// Hold the guard until the UI has consumed the picture.
    pub fn take_frame_for_ui(&self) -> Option<(Frame, Delivery)> {
        let (frame, delivery) = self.mailbox.take_for_ui()?;
        Some((self.adjust_first_frame(frame), delivery))
    }
    /// Change the delivery size without touching the decoder or its clock.
    pub fn set_compact_output(&self, compact: bool) {
        self.mailbox.set_compact(compact);
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            hw.resize();
        }
    }
    /// Change the target in physical pixels without seeking or restarting.
    pub fn set_viewport(&self, pixels: Option<(u32, u32)>) {
        if self.mailbox.set_viewport(pixels) {
            #[cfg(target_os = "macos")]
            if let Some(hw) = &self.hardware {
                hw.resize();
            }
        }
    }

    pub fn set_quality(&self, quality: i32, sharpen: bool) {
        self.mailbox.set_quality(quality, sharpen);
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            hw.resize();
        }
    }

    /// Limit output to the detached window's physical pixels until it closes.
    pub fn set_pip_output(&self, pixels: Option<(u32, u32)>) {
        self.mailbox.set_pip(pixels);
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            hw.resize();
        }
    }
    pub fn position_ms(&self) -> i64 {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.position_ms();
        }
        let Some(vlc) = &self.software else {
            return 0;
        };
        unsafe { (self.api.media_player_get_time)(vlc.player) }
    }
    pub fn duration_ms(&self) -> i64 {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.duration_ms();
        }
        let Some(vlc) = &self.software else {
            return 0;
        };
        self.transport_duration
            .unwrap_or_else(|| unsafe { (self.api.media_player_get_length)(vlc.player) })
    }
    /// Copy only timestamps and display text. A chapter selection is a local
    /// time seek, never execution of a container's chapter commands.
    pub fn chapters(&self) -> Vec<Chapter> {
        #[cfg(target_os = "macos")]
        if self.hardware.is_some() {
            return Vec::new();
        }
        let mut raw = ptr::null_mut();
        let Some(vlc) = &self.software else {
            return Vec::new();
        };
        let mut chapters = Vec::new();
        unsafe {
            let count =
                (self.api.media_player_get_full_chapter_descriptions)(vlc.player, -1, &mut raw);
            if count <= 0 || raw.is_null() {
                return chapters;
            }
            if count <= 512 {
                for &entry in std::slice::from_raw_parts(raw, count as usize) {
                    if let Some(chapter) = entry.as_ref() {
                        chapters.push(Chapter {
                            start_ms: chapter.time_offset,
                            title: display_name(chapter.name),
                        });
                    }
                }
            }
            (self.api.chapter_descriptions_release)(raw, count as u32);
        }
        chapters
    }
    pub fn toggle_pause(&mut self) {
        self.set_paused(self.state() != State::Paused);
    }
    pub fn set_paused(&mut self, pause: bool) {
        self.mailbox.set_paused(pause);
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.pause(pause);
        }
        let Some(vlc) = &self.software else {
            return;
        };
        unsafe { (self.api.media_player_set_pause)(vlc.player, i32::from(pause)) }
    }
    pub fn next_frame(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.step();
        }
        let Some(vlc) = &self.software else {
            return;
        };
        unsafe { (self.api.media_player_next_frame)(vlc.player) }
    }
    // LibVLC 3 exposes exact stepping only in the forward direction.
    pub fn nominal_frame_ms(&self) -> Option<i64> {
        let fps = || {
            self.software.as_ref().map_or(0., |vlc| unsafe {
                (self.api.media_player_get_fps)(vlc.player)
            })
        };
        #[cfg(target_os = "macos")]
        let fps = self
            .hardware
            .as_ref()
            .map_or_else(fps, |hw| hw.fps.min(60.));
        #[cfg(not(target_os = "macos"))]
        let fps = fps();
        (fps.is_finite() && (1.0..=1000.0).contains(&fps)).then(|| (1000. / fps).round() as i64)
    }
    pub fn seek_ms(&mut self, pos: i64) {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.seek(pos, &self.mailbox);
        }
        let Some(vlc) = &self.software else {
            return;
        };
        let end = self.duration_ms();
        if end > 0 {
            unsafe { (self.api.media_player_set_time)(vlc.player, pos.clamp(0, end)) }
        }
    }
    pub fn volume(&self) -> i32 {
        #[cfg(target_os = "macos")]
        if self.hardware.is_some() || self.software.is_none() {
            return self.mix.volume;
        }
        let Some(vlc) = &self.software else {
            return -1;
        };
        unsafe { (self.api.audio_get_volume)(vlc.player) }
    }
    pub fn audio_features(&self) -> (bool, bool) {
        (self.api.filters.is_some(), self.api.voice_available)
    }

    /// Keep the system mixer and the user's volume untouched. VLC copies
    /// the EQ bands immediately. Applying an EQ also resets the filter chain.
    pub fn set_audio_effects(&mut self, level: bool, voice: bool) -> bool {
        if (voice && !self.api.voice_available) || (level && self.api.filters.is_none()) {
            return false;
        }
        let Some(vlc) = &self.software else {
            #[cfg(target_os = "macos")]
            {
                self.mix.level = level;
                self.mix.voice = voice;
                return self
                    .hardware
                    .as_ref()
                    .is_none_or(|hw| hw.effects(level, voice));
            }
            #[cfg(not(target_os = "macos"))]
            return false;
        };
        // SAFETY: all operations use the same live VLC player and a private
        // equalizer that is released after the settings have been copied.
        let applied = unsafe {
            let eq = if voice {
                (self.api.audio_equalizer_new)()
            } else {
                ptr::null_mut()
            };
            if voice && eq.is_null() {
                return false;
            }
            // VLC's 10 bands, 60 Hz to 16 kHz. Emphasize speech around 1–3 kHz.
            let bands = [-5., -4., -1., 2., 4., 5., 2., -1., -3., -4.];
            // VLC 3's EQ scales input by 0.25 (flat preset +12 dB). Leave
            // 3 dB of that gain unused to make room for the presence boost.
            let ready = !voice
                || ((self.api.audio_equalizer_set_preamp)(eq, 9.) == 0
                    && bands.iter().enumerate().all(|(i, db)| {
                        (self.api.audio_equalizer_set_amp_at_index)(eq, *db, i as u32) == 0
                    }));
            let applied = ready && (self.api.media_player_set_equalizer)(vlc.player, eq) == 0;
            if voice {
                (self.api.audio_equalizer_release)(eq);
            }
            applied
                && (!level
                    || self
                        .api
                        .filters
                        .as_ref()
                        .is_some_and(|f| f.compress(vlc.player, voice)))
        };
        #[cfg(target_os = "macos")]
        if applied {
            self.mix.level = level;
            self.mix.voice = voice;
            if let Some(hw) = &self.hardware {
                return hw.effects(level, voice);
            }
        }
        applied
    }

    pub fn set_volume(&mut self, v: i32) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.mix.volume = v.clamp(0, 100);
            if let Some(hw) = &self.hardware {
                hw.volume(self.mix.volume);
                if let Some(vlc) = &self.software {
                    unsafe {
                        (self.api.audio_set_volume)(vlc.player, self.mix.volume);
                    }
                }
                return true;
            }
        }
        let Some(vlc) = &self.software else {
            return true;
        };
        unsafe { (self.api.audio_set_volume)(vlc.player, v.clamp(0, 100)) == 0 }
    }
    pub fn rate(&self) -> f32 {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.rate();
        }
        let Some(vlc) = &self.software else {
            return 1.;
        };
        unsafe { (self.api.media_player_get_rate)(vlc.player) }
    }
    pub fn set_rate(&mut self, v: f32) -> bool {
        if !RATES.contains(&v) {
            return false;
        }
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            hw.set_rate(v);
            return true;
        }
        let Some(vlc) = &self.software else {
            return false;
        };
        unsafe { (self.api.media_player_set_rate)(vlc.player, v) == 0 }
    }
    pub fn audio_track(&self) -> i32 {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.track(true);
        }
        let Some(vlc) = &self.software else {
            return -1;
        };
        unsafe { (self.api.audio_get_track)(vlc.player) }
    }
    pub fn subtitle_track(&self) -> i32 {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.track(false);
        }
        let Some(vlc) = &self.software else {
            return -1;
        };
        unsafe { (self.api.video_get_spu)(vlc.player) }
    }
    pub fn audio_tracks(&self) -> Vec<Track> {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.tracks(true);
        }
        self.tracks(self.api.audio_get_track_description)
            .into_iter()
            .filter(|t| t.id >= 0)
            .collect()
    }
    /// VLC composites captions into its picture. Native streams return plain
    /// text to the same overlay used for translated captions, including PiP.
    pub fn caption(&self, ms: i64) -> String {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.caption(ms);
        }
        let _ = ms;
        String::new()
    }
    pub fn subtitle_tracks(&self) -> Vec<Track> {
        let mut tracks = if self.software.as_ref().is_some_and(|v| v.has_media) {
            self.tracks(self.api.video_get_spu_description)
        } else {
            Vec::new()
        };
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            tracks = hw.tracks(false);
        }
        tracks.retain(|t| t.id >= 0);
        tracks.insert(
            0,
            Track {
                id: -1,
                name: tr("Выключены", "Off").into(),
            },
        );
        tracks
    }
    pub fn set_audio_track(&mut self, id: i32) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.select(true, id);
        }
        let Some(vlc) = &self.software else {
            return false;
        };
        (id == -1 || self.audio_tracks().iter().any(|t| t.id == id))
            && unsafe { (self.api.audio_set_track)(vlc.player, id) == 0 }
    }
    pub fn set_subtitle_track(&mut self, id: i32) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.select(false, id);
        }
        let Some(vlc) = &self.software else {
            return false;
        };
        self.subtitle_tracks().iter().any(|t| t.id == id)
            && unsafe { (self.api.video_set_spu)(vlc.player, id) == 0 }
    }
    fn tracks(
        &self,
        get: unsafe extern "C" fn(*mut ffi::Player) -> *mut ffi::Description,
    ) -> Vec<Track> {
        let Some(vlc) = &self.software else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // VLC owns a linked list until track_description_list_release. Copy
        // its strings while live and never retain the C pointers in the UI.
        unsafe {
            let head = get(vlc.player);
            let mut item = head;
            while !item.is_null() && out.len() < 1024 {
                let node = &*item;
                let name = display_name(node.name);
                out.push(Track {
                    id: node.id,
                    name: if name.is_empty() {
                        format!("{} {}", tr("Дорожка", "Track"), node.id)
                    } else {
                        name
                    },
                });
                item = node.next;
            }
            if !head.is_null() {
                (self.api.track_description_list_release)(head)
            }
        }
        out
    }
}
// The pointer is null or a live, NUL-terminated SDK string.
unsafe fn display_name(name: *const std::ffi::c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(180)
        .collect()
}
impl Drop for VlcPlayer {
    fn drop(&mut self) {
        let Some(vlc) = &self.software else {
            return;
        };
        // Synchronous stop joins the vout before the opaque mailbox is dropped.
        unsafe {
            (self.api.media_player_stop)(vlc.player);
            (self.api.media_player_release)(vlc.player);
            (self.api.release)(vlc.instance);
        }
    }
}
