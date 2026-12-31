//! Fixed GitHub release assets. No metadata or URL from a video can select an executable.
use super::Progress;
use crate::updates::github_binary;
use local_video_library::{locale::tr, volume};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

struct Tool {
    name: &'static str,
    asset: &'static str,
    bytes: usize,
    sha: &'static str,
    unpacked: Option<&'static str>,
}

// https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12
#[cfg(target_os = "macos")]
const YT: Tool = Tool {
    name: "yt-dlp",
    asset: "/repos/yt-dlp/yt-dlp/releases/assets/872332885",
    bytes: 37929376,
    sha: "1f5896e8d8f6a29c97ce1b9831923284cbe852d086a52b9d7286065e5bbed619",
    unpacked: None,
};
#[cfg(windows)]
const YT: Tool = Tool {
    name: "yt-dlp.exe",
    asset: "/repos/yt-dlp/yt-dlp/releases/assets/872332768",
    bytes: 23676803,
    sha: "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6",
    unpacked: None,
};
// https://github.com/denoland/deno/releases/tag/v2.9.10
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const DENO: Tool = Tool {
    name: "deno",
    asset: "/repos/denoland/deno/releases/assets/922222134",
    bytes: 39611127,
    sha: "ca251cc3a3e5372d6e3e45fe897f618b85b810996d23397d5c07c2581e7d0b85",
    unpacked: Some("90b73e204e819c4acdc3ee8be3cbff1730c42a64789dbd0914b6f92523d81c4d"),
};
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const DENO: Tool = Tool {
    name: "deno",
    asset: "/repos/denoland/deno/releases/assets/922068803",
    bytes: 44117220,
    sha: "23cf3f22b41bed39eb3b417f75420125241a6813f82d2e13c582b3d7da54f26c",
    unpacked: Some("3ad871be538d91ea5fcba987fe85baaff15e2ebbe02726d392e1395a7fae2949"),
};
#[cfg(windows)]
const DENO: Tool = Tool {
    name: "deno.exe",
    asset: "/repos/denoland/deno/releases/assets/921740181",
    bytes: 44231544,
    sha: "a450f28de01bcad49005eb4a1963883e871c19a0a1f642292882e5d079f3482d",
    unpacked: Some("428008ea031e5de664a50d321e1f628bde45d6d40d333e861868b1af412340b2"),
};

// Only the exact official release bytes are trusted automatically. A file
// found in a package-manager directory, a shim or a symlink is not evidence
// of its provenance. Constrain symlink targets to the installation root as
// well, and copy verified bytes before running them from Frame's private cache.
fn approved_system_file(
    root: &Path,
    candidate: &Path,
    digest: &str,
    cancel: &crate::updates::DownloadCancel,
) -> Option<PathBuf> {
    let root = volume::local_directory(root).ok()?;
    let path = candidate.canonicalize().ok()?;
    if !path.starts_with(&root)
        || volume::local_directory(path.parent()?).ok()?.as_path() != path.parent()?
        || !matches(&path, digest, cancel)
    {
        return None;
    }
    Some(path)
}

fn system(tool: &Tool, cancel: &crate::updates::DownloadCancel) -> Option<PathBuf> {
    // Finder may not inherit the shell's PATH. Do not execute files from
    // arbitrary PATH entries, the working directory or a removable library.
    let mut dirs = Vec::<(PathBuf, PathBuf)>::new();
    #[cfg(target_os = "macos")]
    for root in ["/opt/homebrew", "/usr/local", "/opt/local"] {
        let root = PathBuf::from(root);
        dirs.push((root.clone(), root.join("bin")));
    }
    if let Some(home) = std::env::home_dir() {
        for name in [".local", ".deno"] {
            let root = home.join(name);
            dirs.push((root.clone(), root.join("bin")));
        }
        #[cfg(windows)]
        for (root, sub) in [
            ("scoop", "shims"),
            ("AppData/Local/Microsoft/WinGet", "Links"),
        ] {
            let root = home.join(root);
            dirs.push((root.clone(), root.join(sub)));
        }
    }
    #[cfg(windows)]
    for base in ["ProgramFiles", "LOCALAPPDATA", "ProgramData"] {
        if let Some(dir) = std::env::var_os(base).map(PathBuf::from) {
            for sub in [
                "yt-dlp",
                "Deno",
                "Programs/yt-dlp",
                "Programs/Deno",
                "chocolatey/bin",
            ] {
                // Root is the individual application/package-manager directory,
                // not all of ProgramData or the user's AppData.
                let root = dir.join(sub);
                dirs.push((root.clone(), root));
            }
        }
    }
    dirs.into_iter()
        .filter(|(root, _)| root.is_absolute())
        .find_map(|(root, dir)| {
            approved_system_file(&root, &dir.join(tool.name), tool.digest(), cancel)
        })
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

const MAX_TOOL_BYTES: u64 = 192 * 1024 * 1024;

fn regular_metadata(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    m.is_file() && m.len() <= MAX_TOOL_BYTES
}

fn open_regular(path: &Path) -> io::Result<File> {
    if !regular_metadata(&path.symlink_metadata()?) || path.canonicalize()? != path {
        return Err(invalid());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Darwin fcntl.h: O_NOFOLLOW | O_NONBLOCK. A replacement FIFO or
        // symlink must not hang the worker or cause an external read.
        options.custom_flags(0x100 | 0x4);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !regular_metadata(&file.metadata()?) {
        return Err(invalid());
    }
    Ok(file)
}

fn matches(path: &Path, expected: &str, cancel: &crate::updates::DownloadCancel) -> bool {
    let Ok(f) = open_regular(path) else {
        return false;
    };
    let mut f = f.take(MAX_TOOL_BYTES + 1);
    let mut count = 0u64;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        if cancel.cancelled() {
            return false;
        }
        match f.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                count += n as u64;
                if count > MAX_TOOL_BYTES {
                    return false;
                }
                hash.update(&buffer[..n]);
            }
            Err(_) => return false,
        }
    }
    let bytes = hash.finalize();
    expected.len() == 64
        && expected.is_ascii()
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| u8::from_str_radix(&expected[i * 2..i * 2 + 2], 16) == Ok(*b))
}

impl Tool {
    fn path(&self, base: &Path) -> PathBuf {
        base.join(format!("{}-{}", &self.sha[..16], self.name))
    }
    fn digest(&self) -> &str {
        self.unpacked.unwrap_or(self.sha)
    }

    fn cache_blocked(&self, base: &Path, cancel: &crate::updates::DownloadCancel) -> bool {
        let path = self.path(base);
        match path.symlink_metadata() {
            Ok(_) => !matches(&path, self.digest(), cancel),
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        }
    }

    fn copy_verified(
        &self,
        source: &Path,
        base: &Path,
        temp: &Path,
        cancel: &crate::updates::DownloadCancel,
    ) -> io::Result<PathBuf> {
        let staged = temp.join(format!("system-{}", self.name));
        let mut input = open_regular(source)?.take(MAX_TOOL_BYTES + 1);
        let mut output = File::create_new(&staged)?;
        let mut buf = [0; 65536];
        loop {
            if cancel.cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
        }
        drop(output);
        // Rehash the actual private copy, rather than trusting the original
        // path to remain unchanged from its discovery to child-process launch.
        if !matches(&staged, self.digest(), cancel) {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o700))?;
        }
        if cancel.cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = self.path(base);
        match fs::hard_link(&staged, &path) {
            Ok(()) => Ok(path),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    && matches(&path, self.digest(), cancel) =>
            {
                Ok(path)
            }
            Err(e) => Err(e),
        }
    }

    fn install(&self, base: &Path, temp: &Path, progress: &Progress) -> io::Result<PathBuf> {
        let label = if self.unpacked.is_some() {
            tr("Установка Deno", "Installing Deno")
        } else {
            tr("Установка yt-dlp", "Installing yt-dlp")
        };
        progress.set(label, 0);
        let source = temp.join(self.name);
        let mut f = File::create_new(&source)?;
        let mut count = 0;
        let mut last = 0;
        github_binary(self.asset, self.bytes, &progress.cancel, &mut |block| {
            progress.check()?;
            count += block.len();
            if count > self.bytes {
                return Err(invalid());
            }
            f.write_all(block)?;
            let percent = (count * 100 / self.bytes) as i32;
            if percent > last {
                progress.set(label, percent);
                last = percent;
            }
            Ok(())
        })?;
        drop(f);
        progress.check()?;
        if count != self.bytes || !matches(&source, self.sha, &progress.cancel) {
            return Err(invalid());
        }
        progress.check()?;
        let binary = if self.unpacked.is_some() {
            let mut archive = zip::ZipArchive::new(File::open(&source)?)?;
            if archive.len() != 1 {
                return Err(invalid());
            }
            let entry = archive.by_index(0)?;
            if entry.name()? != self.name || !entry.is_file() || entry.size() > 192 * 1024 * 1024 {
                return Err(invalid());
            }
            let exe = temp.join("deno-verified");
            let mut output = File::create_new(&exe)?;
            let mut input = entry.take(192 * 1024 * 1024 + 1);
            let mut buf = [0; 65536];
            loop {
                progress.check()?;
                let count = input.read(&mut buf)?;
                if count == 0 {
                    break;
                }
                output.write_all(&buf[..count])?;
            }
            drop(output);
            if !matches(&exe, self.digest(), &progress.cancel) {
                return Err(invalid());
            }
            exe
        } else {
            source
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
        }
        progress.check()?;
        let path = self.path(base);
        // Never replace a system installation or a different existing file.
        fs::hard_link(&binary, &path)?;
        Ok(path)
    }
}

pub(super) struct Tools {
    pub yt: PathBuf,
    pub deno: PathBuf,
    pub system_yt: bool,
}

pub(super) fn missing(base: &Path, retry: bool) -> bool {
    let cancel = crate::updates::DownloadCancel::default();
    let absent = |tool: &Tool, ignore_system| {
        tool.cache_blocked(base, &cancel)
            || (!matches(&tool.path(base), tool.digest(), &cancel)
                && (ignore_system || system(tool, &cancel).is_none()))
    };
    absent(&YT, retry) || absent(&DENO, false)
}

pub(super) fn resolve(
    base: &Path,
    temp: &Path,
    install: bool,
    retry: bool,
    progress: &Progress,
) -> io::Result<Tools> {
    // A corrupt or unexpected entry may be someone's unrelated file or
    // directory. Do not delete it, repeatedly download, or present the
    // installed helper as usable. Fail before any network request.
    progress.check()?;
    let blocked = [&YT, &DENO]
        .into_iter()
        .any(|tool| tool.cache_blocked(base, &progress.cancel));
    progress.check()?;
    if blocked {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let locate = |tool: &Tool, ignore_system: bool| -> io::Result<PathBuf> {
        progress.check()?;
        let cached = tool.path(base);
        if matches(&cached, tool.digest(), &progress.cancel) {
            return Ok(cached);
        }
        if !ignore_system && let Some(p) = system(tool, &progress.cancel) {
            return tool.copy_verified(&p, base, temp, &progress.cancel);
        }
        if !install {
            return Err(io::ErrorKind::NotFound.into());
        }
        tool.install(base, temp, progress)
    };
    let yt = locate(&YT, retry)?;
    let deno = locate(&DENO, false)?;
    Ok(Tools {
        system_yt: yt != YT.path(base),
        yt,
        deno,
    })
}

pub(crate) fn vot_runtime(base: &Path) -> Option<PathBuf> {
    let exe = DENO.path(base);
    let cancel = crate::updates::DownloadCancel::default();
    if matches(&exe, DENO.digest(), &cancel) {
        return Some(exe);
    }
    if DENO.cache_blocked(base, &cancel) {
        return None;
    }
    let source = system(&DENO, &cancel)?;
    let scratch = super::Scratch::new(base).ok()?;
    DENO.copy_verified(&source, base, &scratch.0, &cancel).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_system_tool_stays_within_approved_root_and_matches_hash() {
        let temp = crate::common::Temp::new();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("install");
        fs::create_dir(&root).unwrap();
        let candidate = root.join("helper");
        let other = base.join("external");
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let cancel = crate::updates::DownloadCancel::default();
        fs::write(&candidate, b"other").unwrap();
        fs::write(&other, b"abc").unwrap();
        assert!(approved_system_file(&root, &candidate, hash, &cancel).is_none());
        assert!(approved_system_file(&root, &other, hash, &cancel).is_none());
        fs::write(&candidate, b"abc").unwrap();
        assert_eq!(
            approved_system_file(&root, &candidate, hash, &cancel),
            Some(candidate.canonicalize().unwrap())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = root.join("alias");
            symlink(&other, &alias).unwrap();
            assert!(approved_system_file(&root, &alias, hash, &cancel).is_none());
            let inner = root.join("inner");
            symlink(&candidate, &inner).unwrap();
            assert_eq!(
                approved_system_file(&root, &inner, hash, &cancel),
                Some(candidate)
            );
        }
    }

    #[test]
    fn download_copies_only_verified_system_tool_bytes() {
        let temp = crate::common::Temp::new();
        let base = temp.path().canonicalize().unwrap();
        let scratch = base.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let source = base.join("helper");
        let tool = Tool {
            name: "helper",
            asset: "",
            bytes: 3,
            sha: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            unpacked: None,
        };
        let cancel = crate::updates::DownloadCancel::default();
        fs::write(&source, b"bad").unwrap();
        assert!(
            tool.copy_verified(&source, &base, &scratch, &cancel)
                .is_err()
        );
        assert!(!tool.path(&base).exists());
        fs::remove_file(scratch.join("system-helper")).unwrap();
        fs::write(&source, b"abc").unwrap();
        assert_eq!(
            tool.copy_verified(&source, &base, &scratch, &cancel)
                .unwrap(),
            tool.path(&base)
        );
        fs::write(&source, b"bad").unwrap();
        assert_eq!(fs::read(tool.path(&base)).unwrap(), b"abc");
    }

    #[test]
    fn download_does_not_replace_an_unverified_cache_entry() {
        let temp = crate::common::Temp::new();
        let base = temp.path().canonicalize().unwrap();
        let scratch = base.join("scratch");
        fs::create_dir(&scratch).unwrap();
        let source = base.join("source");
        let tool = Tool {
            name: "helper",
            asset: "",
            bytes: 3,
            sha: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            unpacked: None,
        };
        let cancel = crate::updates::DownloadCancel::default();
        let path = tool.path(&base);
        assert!(!tool.cache_blocked(&base, &cancel));
        fs::write(&source, b"abc").unwrap();
        fs::write(&path, b"unrelated").unwrap();
        assert!(tool.cache_blocked(&base, &cancel));
        assert_eq!(
            tool.copy_verified(&source, &base, &scratch, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"unrelated");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(tool.cache_blocked(&base, &cancel));
        assert!(path.is_dir());
    }

    #[test]
    fn download_rejects_non_regular_or_oversized_executable() {
        let temp = crate::common::Temp::new();
        let base = temp.path().canonicalize().unwrap();
        let path = base.join("oversized");
        File::create_new(&path)
            .unwrap()
            .set_len(MAX_TOOL_BYTES + 1)
            .unwrap();
        assert!(open_regular(&path).is_err());
        #[cfg(target_os = "macos")]
        {
            let fifo = base.join("fifo");
            // No writer and no child process launched from the candidate.
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(open_regular(&fifo).is_err());
        }
    }

    #[test]
    fn download_checks_the_cached_executable_before_use() {
        let temp = crate::common::Temp::new();
        let data = b"abc";
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let cancel = crate::updates::DownloadCancel::default();
        let cached = YT.path(temp.path());
        assert!(!matches(&cached, hash, &cancel));
        fs::write(&cached, data).unwrap();
        assert!(matches(&cached, hash, &cancel));
        assert!(!matches(&cached, YT.digest(), &cancel));
        let stopped = crate::updates::DownloadCancel::default();
        stopped.cancel();
        assert!(!matches(&cached, hash, &stopped));
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&cached, &link).unwrap();
            assert!(!matches(&link, hash, &cancel));
        }
        fs::write(&cached, b"abd").unwrap();
        assert!(!matches(&cached, hash, &cancel));
    }
}
