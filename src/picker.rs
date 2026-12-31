pub mod native;
use super::AppWindow;
use local_video_library::locale::tr;
use local_video_library::volume;
use slint::{SharedString, Weak};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct PickerState {
    path: Option<PathBuf>,
    entries: Vec<PathBuf>,
}

fn home() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .map(PathBuf::from)
        .and_then(|p| volume::local_directory(&p).ok())
}

fn display(path: &Path) -> String {
    if let Some(home) = home()
        && let Ok(relative) = path.strip_prefix(home)
    {
        return Path::new(tr("Домашняя папка", "Home"))
            .join(relative)
            .display()
            .to_string();
    }
    let name = path.to_string_lossy();
    name.strip_prefix(r"\\?\").unwrap_or(&name).to_owned()
}

impl PickerState {
    pub fn selected(&self) -> io::Result<PathBuf> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| io::Error::other("No directory selected"))?;
        let verified = volume::local_directory(path)?;
        if verified != *path {
            return Err(io::Error::other("Directory has changed"));
        }
        std::fs::read_dir(&verified)?;
        Ok(verified)
    }

    pub fn browse(&mut self, index: i32, window: &Weak<AppWindow>) -> io::Result<()> {
        let path = match index {
            -1 => None,
            -2 => self
                .path
                .as_ref()
                .filter(|p| home().as_ref() != Some(p) && p.parent() != Some(Path::new("/Volumes")))
                .and_then(|p| p.parent())
                .map(PathBuf::from),
            _ => Some(
                self.entries
                    .get(index as usize)
                    .ok_or_else(|| io::Error::other("Directory not found"))?
                    .clone(),
            ),
        };
        let (location, entries, names) = if let Some(dir) = path.as_ref() {
            let entries = volume::child_directories(dir)?;
            let names = entries
                .iter()
                .map(|p| {
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string()
                })
                .collect::<Vec<_>>();
            (display(dir), entries, names)
        } else {
            let mut entries = volume::local_drives()?;
            let mut names = entries
                .iter()
                .map(|p| format!("{}  {}", tr("Диск", "Drive"), display(p)))
                .collect::<Vec<_>>();
            if let Some(home) = home() {
                names.insert(0, tr("Домашняя папка", "Home").to_owned());
                entries.insert(0, home);
            }
            (String::new(), entries, names)
        };
        self.path = path;
        self.entries = entries;
        let _ = window.upgrade_in_event_loop(move |w| {
            w.set_location(location.into());
            w.set_choices(
                names
                    .into_iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>()
                    .as_slice()
                    .into(),
            );
            w.set_choose_error("".into());
            w.invoke_directory_ready();
        });
        Ok(())
    }
}
