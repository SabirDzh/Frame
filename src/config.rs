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
