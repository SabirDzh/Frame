//! Produce a disposable video for VOT. Only the selected audio stream is
//! copied from the original. The only mapped video comes from lavfi.
use super::{MediaTools, Output, command, demuxer, download_size, input, run_capped};
use crate::scanner::files::audio::Encoding;
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 512 * 1024 * 1024;

pub struct AudioTrack {
    pub label: String,
    pub m4a: bool,
    pub sample_rate: u32,
    pub channels: u32,
}

impl MediaTools {
    pub fn vot_audio_tracks(
        &self,
        video: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<Vec<AudioTrack>> {
        self.validate()?;
        let mut cmd = command(&self.ffprobe);
        cmd.args(["-v", "error"]);
        input(&mut cmd, demuxer(video)?);
        cmd.args([
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index,codec_name,sample_rate,channels:stream_tags=language",
            "-of",
            "csv=p=0",
        ])
        .arg(video);
        let bytes = run_capped(
            &mut cmd,
            "ffprobe",
            Output::Capture(16384),
            Instant::now(),
            self.timeout,
            cancel,
        )?;
        let mut tracks = Vec::new();
        for row in String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|s| !s.is_empty())
        {
            let mut fields = row.split(',');
            let index = fields.next().and_then(|v| v.parse::<u32>().ok());
            let codec = fields.next().unwrap_or_default();
            if index.is_none()
                || codec.is_empty()
                || !codec
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || tracks.len() >= 64
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let sample_rate = fields
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_default();
            let channels = fields
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_default();
            let mut label = format!("{} · {}", tracks.len() + 1, codec.to_ascii_uppercase());
            if let Some(lang) = fields.next().filter(|s| {
                s.len() == 3 && *s != "und" && s.bytes().all(|b| b.is_ascii_alphabetic())
            }) {
                label.push_str(&format!(" · {}", lang.to_ascii_uppercase()));
            }
            tracks.push(AudioTrack {
                label,
                sample_rate,
                channels,
                m4a: matches!(codec, "aac" | "alac"),
            });
        }
        Ok(tracks)
    }

    pub fn vot_copy(
        &self,
        video: &Path,
        track: usize,
        duration_ms: i64,
        out: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        self.validate()?;
        if track >= 64 || !(1..=14_400_000).contains(&duration_ms) || out.try_exists()? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut cmd = command(&self.ffmpeg);
        cmd.args(["-nostdin", "-n", "-v", "error"]);
        input(&mut cmd, demuxer(video)?);
        cmd.arg("-i")
            .arg(video)
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=256x144:r=1",
                "-map",
                "1:v:0",
                "-map",
                &format!("0:a:{track}"),
                "-map_metadata",
                "-1",
                "-map_metadata:s",
                "-1",
                "-map_chapters",
                "-1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
                "-c:a",
                "copy",
                "-t",
                &format!("{}.{:03}", duration_ms / 1000, duration_ms % 1000),
                "-fs",
                &MAX_BYTES.to_string(),
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(out);
        run_capped(
            &mut cmd,
            "ffmpeg",
            Output::Download(out),
            Instant::now(),
            Duration::from_secs(45),
            cancel,
        )?;
        // -fs can truncate successfully. Never send a clipped or empty track.
        let size = download_size(out)?;
        if !(1..MAX_BYTES).contains(&size) {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut probe = command(&self.ffprobe);
        probe.args(["-v", "error"]);
        input(&mut probe, "mov");
        probe
            .args([
                "-select_streams",
                "a",
                "-show_entries",
                "stream=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(out);
        let audio = run_capped(
            &mut probe,
            "ffprobe",
            Output::Capture(1024),
            Instant::now(),
            self.timeout,
            cancel,
        )?;
        let length = String::from_utf8_lossy(&audio)
            .trim()
            .parse::<f64>()
            .unwrap_or_default();
        if !length.is_finite() || length <= 0.0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

// Export the entire source stream, independent of playback position, playback
// rate, duration metadata, and the cloud service's size and duration limits.
impl MediaTools {
    pub(in crate::scanner) fn write_audio(
        &self,
        video: &Path,
        track: usize,
        output: &Path,
        encoding: Encoding,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        self.validate()?;
        let mut cmd = command(&self.ffmpeg);
        cmd.args(["-nostdin", "-n", "-v", "error", "-xerror"]);
        input(&mut cmd, demuxer(video)?);
        cmd.arg("-i").arg(video).args([
            "-map",
            &format!("0:a:{track}"),
            "-vn",
            "-sn",
            "-dn",
            "-map_metadata",
            "-1",
            "-map_metadata:s",
            "-1",
            "-map_chapters",
            "-1",
        ]);
        let demuxer = match encoding {
            Encoding::Mp3 {
                kbps,
                rate,
                channels,
            } => {
                cmd.args([
                    "-c:a",
                    "libmp3lame",
                    "-b:a",
                    &format!("{kbps}k"),
                    "-ar",
                    &rate.to_string(),
                    "-ac",
                    &channels.to_string(),
                    "-threads",
                    "1",
                    "-f",
                    "mp3",
                ]);
                "mp3"
            }
            Encoding::M4a => {
                cmd.args(["-c:a", "copy", "-f", "mp4"]);
                "mov"
            }
            Encoding::Mka => {
                cmd.args(["-c:a", "copy", "-f", "matroska"]);
                "matroska"
            }
        };
        cmd.arg(output);
        run_capped(
            &mut cmd,
            "ffmpeg",
            Output::Download(output),
            Instant::now(),
            Duration::from_secs(60),
            cancel,
        )?;
        let mut probe = command(&self.ffprobe);
        probe.args(["-v", "error"]);
        if demuxer == "mp3" {
            // MP3 is accepted only for this private output verification.
            probe.args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mp3",
                "-f",
                "mp3",
            ]);
        } else {
            input(&mut probe, demuxer);
        }
        probe
            .args([
                "-read_intervals",
                "%+#1",
                "-show_entries",
                "packet=size",
                "-of",
                "csv=p=0",
            ])
            .arg(output);
        let sample = run_capped(
            &mut probe,
            "ffprobe",
            Output::Capture(1024),
            Instant::now(),
            self.timeout,
            cancel,
        )?;
        if String::from_utf8_lossy(&sample)
            .split([',', '\n', '\r'])
            .next()
            .and_then(|v| v.parse::<u64>().ok())
            .is_none_or(|n| n == 0)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}
