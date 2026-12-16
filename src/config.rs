use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub type ConfigError = io::Error;

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub data: PathBuf,
    pub db: PathBuf,
    pub thumbs: PathBuf,
    pub logs: PathBuf,
}

impl AppPaths {
    /// Slot zero keeps the original schema and location of the first library.
    pub fn library(&self, slot: u32) -> io::Result<Self> {
        self.validate()?;
        if slot == 0 {
            return Ok(self.clone());
        }
        let parent = directory(&self.data, "libraries")?;
        Self::under(&directory(&parent, &slot.to_string())?)
    }

    pub(crate) fn storage_root(&self) -> &Path {
        self.data
            .ancestors()
            .nth(3)
            .filter(|p| {
                p.file_name().is_some_and(|s| s == "LocalVideoLibrary")
                    && self.data.starts_with(p.join("libraries"))
            })
            .unwrap_or(&self.data)
    }

    /// Only the generated name is allowed, even if a database row was modified.
    pub fn preview_bytes(&self, id: i64, name: &str) -> Option<Vec<u8>> {
        use std::io::Read;
        if name != format!("{id}.jpg") || self.thumbs.canonicalize().ok()? != self.thumbs {
            return None;
        }
        let path = self.thumbs.join(name);
        check_output(&path).ok()?;
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(2_097_153)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= 2_097_152 && bytes.starts_with(&[0xff, 0xd8])).then_some(bytes)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.db.parent() != Some(&self.data)
            || self.thumbs != self.data.join("thumbs")
            || self.logs != self.data.join("logs")
            || self.data.file_name() != Some("LocalVideoLibrary".as_ref())
        {
            return Err(io::Error::other("Invalid local storage layout"));
        }
        for path in [&self.data, &self.thumbs, &self.logs] {
            let m = path.symlink_metadata()?;
            if !m.is_dir() || crate::volume::is_link(&m) || path.canonicalize()? != *path {
                return Err(io::Error::other("App storage points outside its location"));
            }
        }
        Ok(())
    }

    pub fn resolve() -> Result<Self, ConfigError> {
        #[cfg(windows)]
        let base = env_path("LOCALAPPDATA")?;
        #[cfg(target_os = "macos")]
        let base = env_path("HOME")?.join("Library/Application Support");
        #[cfg(not(any(windows, target_os = "macos")))]
        let base = env_path("XDG_DATA_HOME")?;
        if !base.is_absolute() {
            return Err(io::Error::other("App data path must be absolute"));
        }
        crate::volume::check_local_path(&base)?;
        fs::create_dir_all(&base)?;
        Self::under(&base)
    }

    fn under(base: &Path) -> io::Result<Self> {
        let data = directory(&base.canonicalize()?, "LocalVideoLibrary")?;
        let thumbs = directory(&data, "thumbs")?;
        let logs = directory(&data, "logs")?;
        let db = data.join("library.sqlite");
        Ok(Self {
            db,
            data,
            thumbs,
            logs,
        })
    }
}
// A hard link can disguise an input video as an existing SQLite or log file.
// Check it without opening it for writing, including on Windows.
pub(crate) fn check_output(path: &Path) -> io::Result<()> {
    let m = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if crate::volume::is_link(&m) || !m.is_file() {
        return Err(io::Error::other("Unsafe output file"));
    }
    #[cfg(unix)]
    {
        // Do not open and close a second descriptor on an SQLite file with POSIX locks.
        use std::os::unix::fs::MetadataExt;
        if m.nlink() != 1 {
            return Err(io::Error::other("Refusing to write a hard-linked file"));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        single_link(&file)
    }
}

pub(crate) fn single_link(file: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    let count = {
        use std::os::unix::fs::MetadataExt;
        file.metadata()?.nlink()
    };
    #[cfg(windows)]
    let count = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        info.nNumberOfLinks
    };
    if count != 1 {
        return Err(io::Error::other("Refusing to write a hard-linked file"));
    }
    Ok(())
}

fn env_path(name: &str) -> io::Result<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other(format!("{name} unavailable")))
}
fn directory(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir()
        || crate::volume::is_link(&metadata)
        || path.canonicalize()?.parent() != Some(parent)
    {
        return Err(io::Error::other("Invalid app data directory"));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_layout_is_local_and_repeatable() {
        let base = env::temp_dir().join(format!("lvl-config-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let p = AppPaths::under(&base).unwrap();
        assert_eq!(
            p.data,
            base.canonicalize().unwrap().join("LocalVideoLibrary")
        );
        assert!(p.thumbs.is_dir() && p.logs.is_dir());
        assert_eq!(p.db, AppPaths::under(&base).unwrap().db);
        fs::remove_dir_all(base).unwrap();
    }
}
