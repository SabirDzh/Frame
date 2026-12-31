//! Text-only sources. No OCR, speech recognition or attachment extraction.
use super::{
    canonical_entry,
    media_tools::{self, MediaTools},
    source_file,
};
use crate::locale::tr;
use crate::volume::{check_local_path, is_link};
use rusqlite::{Connection, params};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_CUES: usize = 30_000;

#[derive(Clone, Debug)]
pub struct Cue {
    pub start: i64,
    pub end: i64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub label: String,
    pub cues: Vec<Cue>,
}

fn invalid() -> io::Error {
    io::Error::other("Invalid subtitle track")
}

fn timestamp(time: &str) -> Option<i64> {
    let (main, fraction) = time.split_once([',', '.'])?;
    if fraction.len() != 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut parts = main.rsplit(':');
    let seconds = parts.next()?.parse::<u32>().ok()?;
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let hours = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if seconds >= 60 || minutes >= 60 || hours > 999 || parts.next().is_some() {
        return None;
    }
    Some(i64::from(hours * 3600 + minutes * 60 + seconds) * 1000 + fraction.parse::<i64>().ok()?)
}

fn clean(raw: &str) -> Option<String> {
    if raw.len() > 8192 || raw.contains('\0') {
        return None;
    }
    let mut line = String::new();
    let mut until = None;
    for c in raw.chars() {
        if let Some(end) = until {
            if c == end {
                until = None;
            }
        } else if c == '<' {
            until = Some('>');
        } else if c == '{' {
            until = Some('}');
        } else if c.is_whitespace() {
            line.push(' ');
        } else if !c.is_control() {
            line.push(c);
        }
    }
    let text = line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn timed_text(input: &str) -> Vec<Cue> {
    let data = input.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    data.split("\n\n")
        .filter_map(|block| {
            let mut lines = block.trim().lines();
            let first = lines.next()?;
            if first.starts_with("NOTE")
                || first.starts_with("STYLE")
                || first.starts_with("WEBVTT")
            {
                return None;
            }
            let timing = if first.contains("-->") {
                first
            } else {
                lines.next()?
            };
            let (from, to) = timing.split_once("-->")?;
            let start = timestamp(from.trim())?;
            let end = timestamp(to.split_whitespace().next()?)?;
            let text = clean(&lines.collect::<Vec<_>>().join("\n"))?;
            (end > start).then_some(Cue { start, end, text })
        })
        .take(MAX_CUES + 1)
        .collect()
}

fn sidecar(root: &Path, video: &Path, ext: &str) -> io::Result<Track> {
    let (path, meta) = canonical_entry(root, &video.with_extension(ext))?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err(invalid());
    }
    read_timed_file(
        &path,
        format!(
            "{} · {}",
            tr("Рядом с видео", "External"),
            ext.to_uppercase()
        ),
    )
}

/// Read a bounded, local SRT/WebVTT track, including translated captions.
pub fn read_timed_file(path: &Path, label: String) -> io::Result<Track> {
    check_local_path(path)?;
    crate::config::check_output(path)?;
    let mut open = fs::OpenOptions::new();
    open.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(0x100 | 0x4); // O_NOFOLLOW | O_NONBLOCK
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = open.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || is_link(&meta) {
        return Err(invalid());
    }
    crate::config::single_link(&file)?;
    let mut input = String::new();
    if file.take(MAX_FILE + 1).read_to_string(&mut input)? as u64 > MAX_FILE {
        return Err(invalid());
    }
    let mut cues = timed_text(&input);
    if cues.is_empty() || cues.len() > MAX_CUES {
        return Err(invalid());
    }
    cues.sort_by_key(|c| c.start);
    Ok(Track { label, cues })
}

// ffprobe prints 16 bytes in a fixed-width hex column followed by a
// human-readable rendering. Never include the right-hand column in the text.
fn packet(codec: &str, dump: &str) -> Option<String> {
    if dump.len() > 40_000 {
        return None;
    }
    let mut bytes = Vec::new();
    for row in dump.lines().filter(|s| !s.is_empty()) {
        let (address, body) = row.split_once(": ")?;
        if usize::from_str_radix(address, 16).ok()? != bytes.len() {
            return None;
        }
        let digits: String = body.get(..39)?.chars().filter(|c| *c != ' ').collect();
        if !digits.is_ascii() || !digits.len().is_multiple_of(2) {
            return None;
        }
        for i in (0..digits.len()).step_by(2) {
            bytes.push(u8::from_str_radix(&digits[i..i + 2], 16).ok()?);
        }
    }
    let text = if codec == "mov_text" {
        let size = u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?) as usize;
        std::str::from_utf8(bytes.get(2..2 + size)?).ok()?
    } else {
        std::str::from_utf8(&bytes).ok()?
    };
    match codec {
        "ass" | "ssa" => clean(
            &text
                .splitn(9, ',')
                .nth(8)?
                .replace("\\N", " ")
                .replace("\\n", " "),
        ),
        "subrip" | "webvtt" | "mov_text" | "text" => clean(text),
        _ => None,
    }
}

fn ms(value: &str) -> Option<i64> {
    let s = value.parse::<f64>().ok()?;
    (s.abs() < 4_000_000.).then(|| (s * 1000.).round() as i64)
}

pub(super) fn text_codec(codec: &str) -> bool {
    matches!(
        codec,
        "ass" | "ssa" | "subrip" | "webvtt" | "mov_text" | "text"
    )
}

fn embedded(bytes: &[u8]) -> rusqlite::Result<Vec<Track>> {
    let db = Connection::open_in_memory()?;
    let Ok(data) = std::str::from_utf8(bytes) else {
        return Ok(vec![]);
    };
    let zero: String = db.query_row(
        "SELECT COALESCE(json_extract(?1,'$.format.start_time'),'0')",
        params![data],
        |r| r.get(0),
    )?;
    let base = ms(&zero).unwrap_or_default();
    let mut streams = db.prepare(
        "SELECT value ->> 'index',value ->> 'codec_name',value ->> '$.tags.language'
        FROM json_each(?1,'$.streams') LIMIT 64",
    )?;
    let mut rows = streams.query(params![data])?;
    let mut tracks = Vec::new();
    while let Some(row) = rows.next()? {
        let index = row.get::<_, i64>(0)?;
        let codec = row.get::<_, String>(1)?;
        if !text_codec(&codec) {
            continue;
        }
        let language = row
            .get::<_, Option<String>>(2)?
            .filter(|s| s.len() <= 12 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            .unwrap_or_default();
        let label = format!(
            "{} {} · {} {}",
            tr("Дорожка", "Track"),
            index + 1,
            codec.to_uppercase(),
            language
        );
        tracks.push((
            index,
            codec,
            Track {
                label,
                cues: Vec::new(),
            },
        ));
    }
    let mut packets = db.prepare(
        "SELECT value ->> 'stream_index',value ->> 'pts_time',
        value ->> 'duration_time',value ->> 'data' FROM json_each(?1,'$.packets')",
    )?;
    let mut rows = packets.query(params![data])?;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        let Some((_, codec, track)) = tracks.iter_mut().find(|t| t.0 == id) else {
            continue;
        };
        if track.cues.len() > MAX_CUES {
            continue;
        }
        let Some(start) = row.get::<_, Option<String>>(1)?.as_deref().and_then(ms) else {
            continue;
        };
        let duration = row
            .get::<_, Option<String>>(2)?
            .as_deref()
            .and_then(ms)
            .unwrap_or(0);
        let Some(text) = row
            .get::<_, Option<String>>(3)?
            .and_then(|s| packet(codec, &s))
        else {
            continue;
        };
        let start = (start - base).max(0);
        track.cues.push(Cue {
            start,
            end: start + duration.max(0),
            text,
        });
    }
    Ok(tracks.into_iter().map(|(_, _, track)| track).collect())
}

// The player has already validated this video. Check only matching
// local sidecars with the same containment and link rules as translation.
#[cfg(target_os = "macos")]
pub(crate) fn adjacent(video: &Path) -> Vec<Track> {
    let Some(root) = video.parent() else {
        return vec![];
    };
    ["srt", "vtt"]
        .into_iter()
        .filter_map(|ext| sidecar(root, video, ext).ok())
        .filter(|t| !t.cues.is_empty() && t.cues.len() <= MAX_CUES)
        .map(|mut track| {
            track.cues.sort_by_key(|cue| cue.start);
            track
        })
        .collect()
}

pub fn read(
    tools: &MediaTools,
    root: &Path,
    relative: &str,
    cancel: &dyn Fn() -> bool,
) -> io::Result<Vec<Track>> {
    check_local_path(root)?;
    let root = root.canonicalize()?;
    let video = source_file(&root, relative)?.0;
    let mut tracks = Vec::new();
    for ext in ["srt", "vtt"] {
        if let Ok(track) = sidecar(&root, &video, ext) {
            tracks.push(track);
        }
    }
    let result = media_tools::subtitle_packets(tools, &video, cancel).and_then(|raw| {
        raw.as_deref()
            .map(embedded)
            .transpose()
            .map_err(|_| invalid())
    });
    match result {
        Ok(Some(mut found)) => tracks.append(&mut found),
        Err(e)
            if e.kind() == io::ErrorKind::Interrupted
                || !tracks.iter().any(|t| !t.cues.is_empty()) =>
        {
            return Err(e);
        }
        _ => {}
    }
    tracks.retain(|t| !t.cues.is_empty() && t.cues.len() <= MAX_CUES);
    for track in &mut tracks {
        track.cues.sort_by_key(|c| c.start);
        let mut next = i64::MAX;
        for cue in track.cues.iter_mut().rev() {
            if cue.end <= cue.start {
                cue.end = (cue.start + 4000).min(next);
            }
            next = cue.start;
        }
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_timed_plain_text_is_read() {
        let input = "\u{FEFF}WEBVTT\r\n\r\nNOTE skip me\r\n\r\n00:01.100 --> 00:02.500 align:start\r\n<b>Привет</b>\r\nмир!\r\n\r\n1\r\n00:00:05,100 --> 00:00:06,500\r\nNext";
        let cues = timed_text(input);
        assert_eq!(cues.len(), 2);
        assert_eq!(
            (cues[0].start, cues[0].end, cues[0].text.as_str()),
            (1100, 2500, "Привет мир!")
        );
        assert_eq!(cues[1].start, 5100);
        assert!(timed_text("file:///private.txt\n#EXTM3U").is_empty());
    }
    #[test]
    fn subtitle_packets_respect_media_start_and_exclude_binary_tracks() {
        let bytes=br#"{"format":{"start_time":"1.0"},"streams":[{"index":3,"codec_name":"subrip"},{"index":4,"codec_name":"dvd_subtitle"}],"packets":[{"stream_index":3,"pts_time":"2.00","duration_time":"3.5","data":"\n00000000: 4865 6c6c 6f                             Hello\n"},{"stream_index":4,"pts_time":"1.0","data":"\n00000000: 1234                                     ..\n"}]}"#;
        let tracks = embedded(bytes).unwrap();
        assert_eq!(tracks.len(), 1);
        let cue = &tracks[0].cues[0];
        assert_eq!(
            (cue.start, cue.end, cue.text.as_str()),
            (1000, 4500, "Hello")
        );
        assert_eq!(
            packet(
                "mov_text",
                "\n00000000: 0002 4869 4142                           ..HiAB\n"
            )
            .as_deref(),
            Some("Hi")
        );
    }
}
