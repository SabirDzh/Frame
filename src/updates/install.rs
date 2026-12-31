//! The UI downloads first. Only the normal shutdown path hands us a verified
//! package, after the player, SQLite connections and indexer have stopped.
use super::{
    VERSION,
    package::{self, EXECUTABLE, ROOT},
};
use local_video_library::volume::local_directory;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
mod windows;

const CONFIRM: &str = "--frame-updated";
const RESTORED: &str = "--frame-restored";
const PREFIX: &str = ".frame-update-";

fn invalid() -> io::Error {
    io::Error::other("Invalid Frame installation")
}

fn hash(path: &Path) -> io::Result<[u8; 32]> {
    package::plain_file(path)?;
    let mut hash = Sha256::new();
    let mut input = fs::File::open(path)?;
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

fn fingerprint(root: &Path) -> io::Result<[u8; 32]> {
    fn add(dir: &Path, digest: &mut Sha256) -> io::Result<()> {
        let mut files = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
        files.sort_by_key(|e| e.file_name());
        for entry in files {
            let name = entry.file_name().into_string().map_err(|_| invalid())?;
            digest.update(name.as_bytes());
            digest.update([0]);
            let metadata = entry.path().symlink_metadata()?;
            if package::reparse(&metadata) {
                // check_tree accepts exactly one relative plugin index link.
                if !cfg!(target_os = "macos") {
                    return Err(invalid());
                }
                digest.update(b"L");
                digest.update(fs::read_link(entry.path())?.as_os_str().as_encoded_bytes());
                digest.update([0]);
            } else if metadata.is_dir() {
                digest.update(b"D");
                add(&entry.path(), digest)?;
                digest.update([0]);
            } else {
                digest.update(b"F");
                digest.update(hash(&entry.path())?);
            }
        }
        Ok(())
    }
    let mut digest = Sha256::new();
    add(root, &mut digest)?;
    Ok(digest.finalize().into())
}

pub(super) struct Staged {
    dir: PathBuf,
    target: PathBuf,
    version: String,
    cleanup: bool,
    fingerprint: [u8; 32],
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.cleanup {
            // Only a new, private scratch directory can be owned by this guard.
            // Never remove a rollback copy when the exchange is incomplete.
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Staged {
    pub fn new(version: &str) -> io::Result<Self> {
        let exe = env::current_exe()?.canonicalize()?;
        let root = exe
            .ancestors()
            .nth(Path::new(EXECUTABLE).components().count())
            .ok_or_else(invalid)?;
        if exe != root.join(EXECUTABLE)
            || (!cfg!(windows) && !root.extension().is_some_and(|s| s == "app"))
        {
            return Err(invalid());
        }
        let target = local_directory(root)?;
        if target != root {
            return Err(invalid());
        }
        #[cfg(windows)]
        windows::installed(&target)?;
        #[cfg(target_os = "macos")]
        package::verify(&target, VERSION)?;
        // Same filesystem as the application, never the media library.
        let parent = if cfg!(windows) {
            root
        } else {
            root.parent().ok_or_else(invalid)?
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let dir = parent.join(format!("{PREFIX}{:08x}{stamp:032x}", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&dir)?;
        let stage = Self {
            dir,
            target,
            version: version.to_owned(),
            cleanup: true,
            fingerprint: [0; 32],
        };
        if local_directory(&stage.dir)? != stage.dir {
            return Err(invalid());
        }
        Ok(stage)
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn seal(&mut self) -> io::Result<()> {
        self.fingerprint = fingerprint(&self.dir.join(ROOT))?;
        #[cfg(windows)]
        {
            let copy = self.dir.join(windows::HELPER);
            fs::copy(self.target.join(EXECUTABLE), &copy)?;
            if hash(&copy)? != hash(&self.target.join(EXECUTABLE))? {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn activate(mut self) -> io::Result<()> {
        #[cfg(windows)]
        let result = windows::handoff(&mut self);
        #[cfg(not(windows))]
        let result = self.install();
        if result.is_err() {
            self.reopen()?;
        }
        Ok(())
    }

    fn reopen(&self) -> io::Result<()> {
        let mut cmd = Command::new(self.target.join(EXECUTABLE));
        cmd.arg(RESTORED);
        #[cfg(windows)]
        windows::cleanup_arg(&mut cmd, &self.dir);
        cmd.spawn().map(|_| ())
    }

    fn install(&mut self) -> io::Result<()> {
        let source = self.dir.join(ROOT);
        if local_directory(&self.target)? != self.target || local_directory(&source)? != source {
            return Err(invalid());
        }
        package::verify(&source, &self.version)?;
        if fingerprint(&source)? != self.fingerprint {
            return Err(invalid());
        }
        #[cfg(windows)]
        {
            windows::installed(&self.target)?;
            self.cleanup = false;
            windows::install(self)
        }
        #[cfg(target_os = "macos")]
        {
            package::verify(&self.target, VERSION)?;
            swap(&source, &self.target)?;
            self.cleanup = false;
            if let Err(e) = self.launch() {
                swap(&source, &self.target)?;
                self.cleanup = true;
                return Err(e);
            }
            self.cleanup = true;
            Ok(())
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        Err(invalid())
    }

    fn launch(&self) -> io::Result<()> {
        let mut cmd = Command::new(self.target.join(EXECUTABLE));
        cmd.arg(CONFIRM).stdin(Stdio::null()).stdout(Stdio::piped());
        #[cfg(windows)]
        windows::cleanup_arg(&mut cmd, &self.dir);
        let mut child = cmd.spawn()?;
        if confirm(&mut child, &self.version, Duration::from_secs(30)) {
            return Ok(());
        }
        if child.try_wait()?.is_none() {
            child.kill()?;
            child.wait()?;
        }
        Err(io::Error::other("Updated Frame did not open"))
    }
}

fn confirm(child: &mut Child, version: &str, timeout: Duration) -> bool {
    let Some(mut out) = child.stdout.take() else {
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let expected = format!("Frame {version}\n").into_bytes();
    if thread::Builder::new()
        .name("frame-ready".into())
        .spawn(move || {
            let mut buf = vec![0; expected.len()];
            let _ = tx.send(out.read_exact(&mut buf).is_ok() && buf == expected);
        })
        .is_err()
    {
        return false;
    }
    rx.recv_timeout(timeout) == Ok(true) && matches!(child.try_wait(), Ok(None))
}

#[cfg(target_os = "macos")]
fn swap(a: &Path, b: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn renamex_np(
            src: *const std::ffi::c_char,
            dest: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    const RENAME_SWAP: u32 = 2;
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    // Both names remain present throughout this same-volume atomic exchange.
    if unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn bootstrap() -> io::Result<bool> {
    #[cfg(windows)]
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == windows::SWITCH)
    {
        windows::apply()?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn startup_notice() -> Option<crate::UpdateStatus> {
    let arg = env::args_os().nth(1)?;
    if arg != CONFIRM && arg != RESTORED {
        return None;
    }
    #[cfg(windows)]
    windows::cleanup_after_exit();
    if arg == RESTORED {
        return Some(crate::UpdateStatus::Restored);
    }
    // Scheduled inside the event loop: a failed UI startup must not commit
    // the update. Never put a user path in the acknowledgement.
    slint::Timer::single_shot(Duration::ZERO, || {
        let mut output = io::stdout().lock();
        let _ = writeln!(output, "Frame {VERSION}");
        let _ = output.flush();
    });
    Some(crate::UpdateStatus::Installed)
}

#[cfg(test)]
mod seal_tests {
    use super::*;
    #[test]
    fn publisher_signature_seal_detects_changed_staging_tree() {
        let d = crate::common::Temp::new();
        let file = d.path().join("tool");
        fs::write(&file, b"v1").unwrap();
        let before = fingerprint(d.path()).unwrap();
        fs::write(&file, b"v2").unwrap();
        assert_ne!(before, fingerprint(d.path()).unwrap());
        fs::write(&file, b"v1").unwrap();
        assert_eq!(before, fingerprint(d.path()).unwrap());
        fs::rename(&file, d.path().join("other")).unwrap();
        assert_ne!(before, fingerprint(d.path()).unwrap());
    }
}
