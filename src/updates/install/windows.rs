//! Windows may keep the executable and loaded VLC DLLs mapped until process
//! exit. A temporary copy of this exact binary performs the switch. No shell,
//! elevated token, arbitrary target argument or external installer is used.
use super::*;
use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};
pub(super) const HELPER: &str = "FrameSwitch.exe";
pub(super) const SWITCH: &str = "--frame-switch";
const DIRS: [&str; 3] = ["FFmpeg", "VideoLAN", "tools"];

pub(super) fn installed(target: &Path) -> io::Result<()> {
    package::plain_file(&target.join(EXECUTABLE))?;
    for name in DIRS {
        package::check_tree(target, name)?;
    }
    Ok(())
}

pub(super) fn hash(path: &Path) -> io::Result<[u8; 32]> {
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

pub(super) fn fingerprint(root: &Path) -> io::Result<[u8; 32]> {
    fn add(dir: &Path, digest: &mut Sha256) -> io::Result<()> {
        let mut files = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
        files.sort_by_key(|e| e.file_name());
        for entry in files {
            let name = entry.file_name().into_string().map_err(|_| invalid())?;
            digest.update(name.as_bytes());
            digest.update([0]);
            if entry.file_type()?.is_dir() {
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

fn valid_name(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .is_some_and(|s| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) fn handoff(stage: &mut Staged) -> io::Result<()> {
    let exe = stage.dir.join(HELPER);
    if hash(&exe)? != hash(&stage.target.join(EXECUTABLE))? {
        return Err(invalid());
    }
    let mut helper = Command::new(exe)
        .arg(SWITCH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .current_dir(&stage.target)
        .spawn()?;
    {
        let mut input = helper.stdin.take().ok_or_else(invalid)?;
        input.write_all(&stage.fingerprint)?;
        input.write_all(&std::process::id().to_le_bytes())?;
        input.write_all(stage.version.as_bytes())?;
    }
    if !confirm(&mut helper, VERSION, Duration::from_secs(10)) {
        let _ = helper.kill();
        let _ = helper.wait();
        return Err(invalid());
    }
    stage.cleanup = false;
    Ok(())
}

pub(in crate::updates) fn apply() -> io::Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let dir = local_directory(exe.parent().ok_or_else(invalid)?)?;
    let target = local_directory(dir.parent().ok_or_else(invalid)?)?;
    if exe != dir.join(HELPER)
        || !dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(valid_name)
        || hash(&exe)? != hash(&target.join(EXECUTABLE))?
    {
        return Err(invalid());
    }
    let mut input = io::stdin().lock();
    let mut fingerprint = [0; 32];
    let mut id = [0; 4];
    let mut version = String::new();
    input.read_exact(&mut fingerprint)?;
    input.read_exact(&mut id)?;
    input.take(80).read_to_string(&mut version)?;
    let parse = crate::updates::parse_version;
    if parse(&version) <= parse(VERSION) {
        return Err(invalid());
    }
    let pid = u32::from_le_bytes(id);
    if !dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&format!("{PREFIX}{pid:08x}"))
    {
        return Err(invalid());
    }
    // Hold a handle to this exact process before signalling the parent.
    let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if parent.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut stage = Staged {
        dir,
        target,
        version,
        cleanup: false,
        fingerprint,
    };
    let sent = writeln!(io::stdout(), "Frame {VERSION}").and_then(|_| io::stdout().flush());
    let exited = unsafe {
        let ok = sent.is_ok() && WaitForSingleObject(parent, 30000) == WAIT_OBJECT_0;
        CloseHandle(parent);
        ok
    };
    if !exited {
        return Err(invalid());
    }
    if stage.install().is_err() {
        stage.reopen()?;
    }
    Ok(())
}

pub(super) fn cleanup_arg(cmd: &mut Command, dir: &Path) {
    if let Some(name) = dir.file_name() {
        cmd.arg(name);
    }
}

pub(super) fn cleanup_after_exit() {
    let Some(name) = env::args_os()
        .nth(2)
        .and_then(|n| n.into_string().ok())
        .filter(|n| valid_name(n))
    else {
        return;
    };
    let Ok(exe) = env::current_exe().and_then(|path| path.canonicalize()) else {
        return;
    };
    let Some(root) = exe.parent() else {
        return;
    };
    let dir = root.join(name);
    if local_directory(&dir).ok().as_ref() != Some(&dir) {
        return;
    }
    // Only the still-running helper can remain mapped. Never recursively
    // remove a directory here: it could contain an unfinished rollback.
    let _ = thread::Builder::new()
        .name("frame-cleanup".into())
        .spawn(move || {
            for _ in 0..200 {
                thread::sleep(Duration::from_millis(150));
                if fs::remove_file(dir.join(HELPER)).is_ok() {
                    let _ = fs::remove_dir(dir);
                    break;
                }
            }
        });
}

fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    for _ in 0..30 {
        match fs::rename(src, dst) {
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                thread::sleep(Duration::from_millis(100))
            }
            other => return other,
        }
    }
    fs::rename(src, dst)
}

// The running copy may share its folder with videos, shortcuts, or other
// software. Replace only the four package entries, with the EXE committed last.
pub(super) fn install(stage: &Staged) -> io::Result<()> {
    let src = stage.dir.join(ROOT);
    let backup = stage.dir.join("previous");
    let old = &stage.target;
    fs::create_dir(&backup)?;
    let mut saved = 0;
    let mut installed = 0;
    let mut switched = false;
    let result = (|| -> io::Result<()> {
        fs::copy(old.join(EXECUTABLE), backup.join(EXECUTABLE))?;
        for name in DIRS {
            move_path(&old.join(name), &backup.join(name))?;
            saved += 1;
            move_path(&src.join(name), &old.join(name))?;
            installed += 1;
        }
        move_path(&src.join(EXECUTABLE), &old.join(EXECUTABLE))?;
        switched = true;
        stage.launch()
    })();
    if result.is_err() {
        if switched {
            move_path(&backup.join(EXECUTABLE), &old.join(EXECUTABLE))?;
        }
        for i in (0..saved).rev() {
            let name = DIRS[i];
            if i < installed {
                move_path(&old.join(name), &src.join(name))?;
            }
            move_path(&backup.join(name), &old.join(name))?;
        }
    }
    for path in [src, backup] {
        if package::check_tree(&path, "").is_ok() {
            let _ = fs::remove_dir_all(path);
        }
    }
    result
}
