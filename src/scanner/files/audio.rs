//! User-requested audio export. Only write a new file beside the video or in a folder selected by the user.
use super::{native, valid_name};
use crate::{
    config,
    scanner::{dir_id, media_tools::MediaTools, source_file},
    volume,
};
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

/// Only the native chooser supplies this path. Keep the directory identity
/// across the interval between selection, encoding and publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    path: PathBuf,
    identity: (u64, u64),
}

impl Destination {
    pub fn select(path: &Path) -> io::Result<Self> {
        let path = volume::local_directory(path)?;
        if !native::writable(&path) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let identity = dir_id(&path, &path.symlink_metadata()?)?;
        Ok(Self { path, identity })
    }

    fn checked(&self) -> io::Result<&Path> {
        if Self::select(&self.path)? != *self {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(&self.path)
    }
}

#[derive(Default)]
pub struct AudioExport {
    pub track: usize,
    pub mp3_kbps: Option<i32>,
    pub folder: Option<Destination>,
}

#[derive(Clone, Copy)]
pub(in crate::scanner) enum Encoding {
    M4a,
    Mka,
    Mp3 { kbps: i32, rate: u32, channels: u8 },
}

struct Stage {
    folder: PathBuf,
    identity: (u64, u64),
}
impl Stage {
    fn new(parent: &Path) -> io::Result<Self> {
        let nonce: String = rusqlite::Connection::open_in_memory()
            .and_then(|db| db.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0)))
            .map_err(io::Error::other)?;
        let folder = parent.join(format!(".frame-export-{nonce}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&folder)?;
        }
        #[cfg(windows)]
        fs::create_dir(&folder)?;
        let identity = dir_id(&folder, &folder.symlink_metadata()?)?;
        Ok(Self { folder, identity })
    }
    fn checked(&self) -> io::Result<PathBuf> {
        if volume::local_directory(&self.folder)? != self.folder
            || dir_id(&self.folder, &self.folder.symlink_metadata()?)? != self.identity
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(self.folder.join("audio.part"))
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if let Ok(file) = self.checked() {
            let _ = fs::remove_file(file);
            let _ = fs::remove_dir(&self.folder);
        }
    }
}

pub fn export_audio(
    tools: &MediaTools,
    root: &Path,
    relative: &str,
    options: &AudioExport,
    cancel: &dyn Fn() -> bool,
) -> io::Result<String> {
    let source = || {
        if volume::local_directory(root)? != root {
            return Err(io::Error::from(ErrorKind::InvalidInput));
        }
        let (file, stamp) = source_file(root, relative)?;
        let identity = dir_id(&file, &file.symlink_metadata()?)?;
        Ok((file, stamp, identity))
    };
    let original = source()?;
    let file = &original.0;
    let track = options.track;
    let tracks = tools.vot_audio_tracks(file, cancel)?;
    let audio = tracks.get(track).ok_or(ErrorKind::InvalidInput)?;
    let (encoding, ext) = match options.mp3_kbps {
        Some(kbps @ (64 | 96 | 128 | 192 | 256 | 320)) => (
            Encoding::Mp3 {
                kbps,
                rate: if audio.sample_rate == 48000 {
                    48000
                } else {
                    44100
                },
                channels: if audio.channels == 1 { 1 } else { 2 },
            },
            "mp3",
        ),
        Some(_) => return Err(ErrorKind::InvalidInput.into()),
        None if audio.m4a => (Encoding::M4a, "m4a"),
        None => (Encoding::Mka, "mka"),
    };
    let default;
    let destination = if let Some(folder) = &options.folder {
        folder
    } else {
        default = Destination::select(file.parent().ok_or(ErrorKind::InvalidInput)?)?;
        &default
    };
    let parent = destination.checked()?;
    if !parent.starts_with(root) || !volume::same_library_volume(root, parent)? {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let stage = Stage::new(parent)?;
    let tmp = stage.checked()?;
    tools.write_audio(file, track, &tmp, encoding, cancel)?;
    if source()? != original || stage.checked()? != tmp {
        return Err(ErrorKind::InvalidData.into());
    }
    config::check_output(&tmp)?;
    // The exported conversation must not become world-readable because
    // FFmpeg inherited a permissive umask in a shared library directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    let mut stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("Frame");
    while stem.len() > 210 {
        stem = &stem[..stem.char_indices().next_back().unwrap().0];
    }
    if !valid_name(stem) {
        stem = "Frame";
    }
    for i in 1..=999 {
        if cancel() {
            return Err(ErrorKind::Interrupted.into());
        }
        let suffix = if i == 1 {
            String::new()
        } else {
            format!(" ({i})")
        };
        let name = format!("{stem} - Audio {}{suffix}.{ext}", track + 1);
        if !valid_name(&name) {
            return Err(ErrorKind::InvalidInput.into());
        }
        match native::rename_exclusive(&tmp, &destination.checked()?.join(&name)) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            result => result?,
        }
        return Ok(name);
    }
    Err(ErrorKind::AlreadyExists.into())
}
