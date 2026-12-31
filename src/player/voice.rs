//! Only a local MP3 in the application cache may drive the second player.
//! Do not add MP3s to the video scanner or pass remote URLs to libVLC.
use super::{Output, PreparedMedia, VlcPlayer, file_uri, invalid};
use crate::{config, volume};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct VoiceSource {
    path: PathBuf,
    pub duration_ms: Option<i64>,
}
impl VoiceSource {
    pub fn read(path: &Path) -> io::Result<Self> {
        if path.extension().is_none_or(|s| s != "mp3")
            || !path.is_absolute()
            || volume::local_directory(path.parent().ok_or_else(invalid)?)?
                != path.parent().unwrap()
        {
            return Err(invalid());
        }
        config::check_output(path)?;
        let mut f = File::open(path)?;
        config::single_link(&f)?;
        let len = f.metadata()?.len();
        if !(128..=384 * 1024 * 1024).contains(&len) {
            return Err(invalid());
        }
        let mut tag = [0; 10];
        f.read_exact(&mut tag)?;
        let start = if tag.starts_with(b"ID3") {
            if tag[6..].iter().any(|b| *b >= 128) {
                return Err(invalid());
            }
            10 + tag[6..]
                .iter()
                .fold(0u64, |size, b| size * 128 + u64::from(*b))
        } else {
            0
        };
        f.seek(SeekFrom::Start(start))?;
        let mut h = [0; 64];
        f.read_exact(&mut h)?;
        // MPEG audio Layer III. Read the frame count in the Xing/Info header
        // when present so a link to a different cut can be rejected up front.
        let version = (h[1] >> 3) & 3;
        let freq = (h[2] >> 2) & 3;
        if h[0] != 255
            || h[1] & 0xe6 != 0xe2
            || version == 1
            || freq == 3
            || matches!(h[2] >> 4, 0 | 15)
        {
            return Err(invalid());
        }
        let mono = h[3] >> 6 == 3;
        let side = match (version == 3, mono) {
            (true, false) => 32,
            (false, true) => 9,
            _ => 17,
        };
        let x = &h[4 + side..];
        let duration_ms = if matches!(&x[..4], b"Info" | b"Xing") && x[7] & 1 == 1 {
            let count = u32::from_be_bytes(x[8..12].try_into().unwrap());
            let hz = [44100, 48000, 32000][freq as usize];
            Some(i64::from(count) * if version == 0 { 2304000 } else { 1152000 } / hz)
        } else {
            None
        };
        Ok(Self {
            path: path.to_owned(),
            duration_ms,
        })
    }

    pub fn play(&self, ms: i64, volume: i32, rate: f32) -> io::Result<VlcPlayer> {
        let mut player = VlcPlayer::create(Output::Voice)?;
        player.init_software()?;
        player.set_volume(volume);
        player.open_voice(self, ms)?;
        player.set_rate(rate);
        Ok(player)
    }
}
impl VlcPlayer {
    /// Bind an auxiliary renderer to the VideoToolbox audio clock if available.
    pub fn attach_voice(&mut self, voice: Option<&VoiceSource>, level: i32) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            let uri = if let Some(source) = voice {
                let Ok(uri) =
                    config::check_output(&source.path).and_then(|_| file_uri(&source.path))
                else {
                    return false;
                };
                Some(uri)
            } else {
                None
            };
            return hw.attach_voice(uri.as_deref(), level);
        }
        let _ = (voice, level);
        false
    }
    pub fn voice_time(&self) -> Option<i64> {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            return hw.voice_time();
        }
        None
    }
    pub fn voice_volume(&self, level: i32) {
        #[cfg(target_os = "macos")]
        if let Some(hw) = &self.hardware {
            hw.voice_volume(level);
        }
        let _ = level;
    }

    pub(super) fn open_voice(&mut self, voice: &VoiceSource, ms: i64) -> io::Result<()> {
        config::check_output(&voice.path)?;
        self.open_prepared(
            PreparedMedia {
                uri: file_uri(&voice.path)?,
                demux: c":demux=avformat",
                transport_duration: None,
                #[cfg(target_os = "macos")]
                matrix: None,
                #[cfg(target_os = "macos")]
                path: voice.path.clone(),
            },
            ms.max(0),
        )
    }
}
