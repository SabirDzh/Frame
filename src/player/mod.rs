#[cfg(test)]
mod audio_tests;
mod frames;
mod vlc_ffi;

use crate::locale::tr;
use crate::{scanner, volume};
pub use frames::Frame;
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

pub struct VlcPlayer {
    api: &'static ffi::Api,
    instance: *mut ffi::Instance,
    player: *mut ffi::Player,
    has_media: bool,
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
        "mp4" | "m4v" | "mov"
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
        "wmv"
            if h.starts_with(
                b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c",
            ) =>
        {
            c":demux=asf"
        }
        "ts" if [(0, 188), (4, 192), (0, 204)]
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

#[derive(Clone, Copy, PartialEq)]
enum Output {
    Player,
    Sampler,
    Card,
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
        let preview = output != Output::Player;
        let api = ffi::api()?;
        // avformat is used solely for FLV. All other demuxers are explicitly
        // selected by input(). Do not scan for external subtitles/segments.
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
            c"--avformat-format=flv",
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
            Output::Player => {}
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
        let mut mailbox = Box::<frames::Mailbox>::default();
        unsafe {
            (api.video_set_callbacks)(
                player,
                frames::lock,
                None,
                frames::display,
                ptr::from_mut(&mut *mailbox).cast(),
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
        Ok(Self {
            api,
            instance,
            player,
            has_media: false,
            mailbox,
        })
    }

    pub fn open_file(&mut self, path: &Path, start_pos_ms: i64) -> io::Result<()> {
        let (uri, demux) = input(path)?;
        let media = unsafe { (self.api.media_new_location)(self.instance, uri.as_ptr()) };
        if media.is_null() {
            return Err(invalid());
        }
        // Options are constants or an integer from SQLite. No path, tag or
        // language name is interpolated into a VLC option.
        unsafe {
            (self.api.media_add_option)(media, demux.as_ptr());
            if start_pos_ms > 0 {
                let start = CString::new(format!(
                    ":start-time={}.{:03}",
                    start_pos_ms / 1000,
                    start_pos_ms % 1000
                ))
                .unwrap();
                (self.api.media_add_option)(media, start.as_ptr());
            }
            // Stopping a brand-new LibVLC 3 player destroys its initial audio
            // output, dropping volume changes made before the first frame.
            if self.has_media {
                (self.api.media_player_stop)(self.player);
                self.take_frame();
            }
            (self.api.media_player_set_media)(self.player, media);
            self.has_media = true;
            (self.api.media_release)(media);
            if (self.api.media_player_play)(self.player) != 0 {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn state(&self) -> State {
        match unsafe { (self.api.media_player_get_state)(self.player) } {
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
    pub fn take_frame(&self) -> Option<Frame> {
        self.mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
    pub fn position_ms(&self) -> i64 {
        unsafe { (self.api.media_player_get_time)(self.player) }
    }
    pub fn duration_ms(&self) -> i64 {
        unsafe { (self.api.media_player_get_length)(self.player) }
    }
    /// Copy only timestamps and display text. A chapter selection is a local
    /// time seek, never execution of a container's chapter commands.
    pub fn chapters(&self) -> Vec<Chapter> {
        let mut raw = ptr::null_mut();
        let mut chapters = Vec::new();
        unsafe {
            let count =
                (self.api.media_player_get_full_chapter_descriptions)(self.player, -1, &mut raw);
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
        unsafe { (self.api.media_player_set_pause)(self.player, i32::from(pause)) }
    }
    pub fn next_frame(&mut self) {
        unsafe { (self.api.media_player_next_frame)(self.player) }
    }
    // LibVLC 3 exposes exact stepping only in the forward direction.
    pub fn nominal_frame_ms(&self) -> Option<i64> {
        let fps = unsafe { (self.api.media_player_get_fps)(self.player) };
        (fps.is_finite() && (1.0..=1000.0).contains(&fps)).then(|| (1000. / fps).round() as i64)
    }
    pub fn seek_ms(&mut self, pos: i64) {
        let end = self.duration_ms();
        if end > 0 {
            unsafe { (self.api.media_player_set_time)(self.player, pos.clamp(0, end)) }
        }
    }
    pub fn volume(&self) -> i32 {
        unsafe { (self.api.audio_get_volume)(self.player) }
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
        // SAFETY: all operations use the same live VLC player and a private
        // equalizer that is released after the settings have been copied.
        unsafe {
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
            let applied = ready && (self.api.media_player_set_equalizer)(self.player, eq) == 0;
            if voice {
                (self.api.audio_equalizer_release)(eq);
            }
            applied
                && (!level
                    || self
                        .api
                        .filters
                        .as_ref()
                        .is_some_and(|f| f.compress(self.player, voice)))
        }
    }

    pub fn set_volume(&mut self, v: i32) -> bool {
        unsafe { (self.api.audio_set_volume)(self.player, v.clamp(0, 100)) == 0 }
    }
    pub fn rate(&self) -> f32 {
        unsafe { (self.api.media_player_get_rate)(self.player) }
    }
    pub fn set_rate(&mut self, v: f32) -> bool {
        RATES.contains(&v) && unsafe { (self.api.media_player_set_rate)(self.player, v) == 0 }
    }
    pub fn audio_track(&self) -> i32 {
        unsafe { (self.api.audio_get_track)(self.player) }
    }
    pub fn subtitle_track(&self) -> i32 {
        unsafe { (self.api.video_get_spu)(self.player) }
    }
    pub fn audio_tracks(&self) -> Vec<Track> {
        self.tracks(self.api.audio_get_track_description)
            .into_iter()
            .filter(|t| t.id >= 0)
            .collect()
    }
    pub fn subtitle_tracks(&self) -> Vec<Track> {
        let mut tracks = self.tracks(self.api.video_get_spu_description);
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
        (id == -1 || self.audio_tracks().iter().any(|t| t.id == id))
            && unsafe { (self.api.audio_set_track)(self.player, id) == 0 }
    }
    pub fn set_subtitle_track(&mut self, id: i32) -> bool {
        self.subtitle_tracks().iter().any(|t| t.id == id)
            && unsafe { (self.api.video_set_spu)(self.player, id) == 0 }
    }
    fn tracks(
        &self,
        get: unsafe extern "C" fn(*mut ffi::Player) -> *mut ffi::Description,
    ) -> Vec<Track> {
        let mut out = Vec::new();
        // VLC owns a linked list until track_description_list_release. Copy
        // its strings while live and never retain the C pointers in the UI.
        unsafe {
            let head = get(self.player);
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
        // Synchronous stop joins the vout before the opaque mailbox is dropped.
        unsafe {
            (self.api.media_player_stop)(self.player);
            (self.api.media_player_release)(self.player);
            (self.api.release)(self.instance);
        }
    }
}
