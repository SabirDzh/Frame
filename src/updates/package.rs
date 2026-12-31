//! Only extract Frame's known package layout into a fresh private directory.
//! Neither filenames nor symlink targets from the network go to a shell.
use super::{Asset, transport};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::Path,
};
use zip::{CompressionMethod, ZipArchive};

pub(super) const ROOT: &str = if cfg!(windows) { "Frame" } else { "Frame.app" };
pub(super) const EXECUTABLE: &str = if cfg!(windows) {
    "Frame.exe"
} else {
    "Contents/MacOS/Frame"
};
const PLUGINS: &str = "Contents/Frameworks/vlc/plugins/plugins.dat";
const LINK: &str = "../../../Resources/plugins.dat";
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 2048;

fn invalid() -> io::Error {
    io::Error::other("Invalid Frame package")
}

pub(super) fn receive(
    asset: &Asset,
    dir: &Path,
    cancel: &transport::DownloadCancel,
    progress: impl FnMut(i32) -> io::Result<()>,
) -> io::Result<()> {
    receive_from(asset, dir, progress, |sink| {
        transport::download(asset, cancel, sink)
    })
}

fn receive_from(
    asset: &Asset,
    dir: &Path,
    mut progress: impl FnMut(i32) -> io::Result<()>,
    get: impl FnOnce(&mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()>,
) -> io::Result<()> {
    let path = dir.join("release.zip");
    let mut file = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut shown = 0;
    get(&mut |block| {
        size += block.len();
        if size > asset.size {
            return Err(invalid());
        }
        file.write_all(block)?;
        hash.update(block);
        let percent = (size * 100 / asset.size) as i32;
        if percent != shown {
            shown = percent;
            progress(percent)?;
        }
        Ok(())
    })?;
    if size != asset.size || hash.finalize().as_slice() != asset.sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SHA-256 or size mismatch",
        ));
    }
    progress(101)?;
    file.rewind()?;
    unpack(file, dir)?;
    fs::remove_file(path)?;
    verify(&dir.join(ROOT), &asset.version)
}

fn allowed_file(path: &str) -> bool {
    let Some((parent, name)) = path.rsplit_once('/') else {
        return cfg!(windows) && path == "Frame.exe";
    };
    let is_notice = match parent {
        "FFmpeg" => matches!(name, "COPYING.LGPLv2.1" | "LICENSE.md" | "README.txt"),
        "VideoLAN" => matches!(
            name,
            "COPYING" | "COPYING.LIB" | "AUTHORS.txt" | "THANKS.txt" | "README.txt"
        ),
        _ => false,
    };
    if cfg!(windows) {
        return is_notice
            || matches!(
                path,
                "tools/ffmpeg.exe"
                    | "tools/ffprobe.exe"
                    | "tools/vlc/libvlc.dll"
                    | "tools/vlc/libvlccore.dll"
            )
            || (parent == "tools/vlc/plugins"
                && name.starts_with("lib")
                && name.ends_with("_plugin.dll"));
    }
    matches!(
        path,
        "Contents/Info.plist"
            | "Contents/MacOS/Frame"
            | "Contents/_CodeSignature/CodeResources"
            | "Contents/Helpers/ffmpeg"
            | "Contents/Helpers/ffprobe"
            | "Contents/Frameworks/libvlc.dylib"
            | "Contents/Frameworks/libvlccore.dylib"
            | "Contents/Resources/Frame.icns"
            | "Contents/Resources/plugins.dat"
            | PLUGINS
    ) || (parent == "Contents/Frameworks/vlc/plugins"
        && name.starts_with("lib")
        && name.ends_with("_plugin.dylib"))
        || (parent == "Contents/Resources/FFmpeg"
            && matches!(name, "COPYING.LGPLv2.1" | "LICENSE.md" | "README.txt"))
        || (parent == "Contents/Resources/VideoLAN"
            && matches!(
                name,
                "COPYING" | "COPYING.LIB" | "AUTHORS.txt" | "THANKS.txt" | "README.txt"
            ))
}

fn safe_name(name: &str) -> bool {
    name.len() <= 240
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

pub(super) fn unpack(input: impl Read + Seek, dir: &Path) -> io::Result<()> {
    let mut zip = ZipArchive::new(input)?;
    if zip.len() > MAX_ENTRIES {
        return Err(invalid());
    }
    let mut left = MAX_UNPACKED;
    let mut used = HashSet::new();
    let root = dir.join(ROOT);
    fs::create_dir(&root)?;
    let mut link = false;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name()?.into_owned();
        if !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) || entry.encrypted()
            || name.as_bytes() != entry.name_raw()
            || !safe_name(name.strip_suffix('/').unwrap_or(&name))
        {
            return Err(invalid());
        }
        let rel = name
            .strip_prefix(ROOT)
            .and_then(|n| n.strip_prefix('/'))
            .ok_or_else(invalid)?;
        // Directories are created exclusively as parents of accepted files.
        if entry.is_dir() && !entry.is_symlink() && entry.size() == 0 {
            continue;
        }
        if !allowed_file(rel) || !used.insert(rel.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let len = entry.size();
        left = left.checked_sub(len).ok_or_else(invalid)?;
        if entry.is_symlink() {
            if cfg!(windows) || rel != PLUGINS || len != LINK.len() as u64 {
                return Err(invalid());
            }
            let mut value = String::new();
            entry.take(len + 1).read_to_string(&mut value)?;
            if value != LINK {
                return Err(invalid());
            }
            link = true;
            continue;
        }
        if rel == PLUGINS || len > 128 * 1024 * 1024 || len == 0 {
            return Err(invalid());
        }
        let dest = root.join(rel);
        fs::create_dir_all(dest.parent().ok_or_else(invalid)?)?;
        let mut out = File::create_new(&dest)?;
        if io::copy(&mut (&mut entry).take(len + 1), &mut out)? != len {
            return Err(invalid());
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            if rel == EXECUTABLE || rel.starts_with("Contents/Helpers/") || rel.ends_with(".dylib")
            {
                out.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
        }
        out.sync_all()?;
    }
    if !cfg!(windows) && !link {
        return Err(invalid());
    }
    #[cfg(target_os = "macos")]
    std::os::unix::fs::symlink(LINK, root.join(PLUGINS))?;
    Ok(())
}

pub(super) fn plain_file(path: &Path) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() == 0 || reparse(&meta) {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

// Existing user content next to Frame.exe is never moved. Refuse to replace
// a managed directory containing unrelated files, junctions or other links.
pub(super) fn check_tree(root: &Path, rel: &str) -> io::Result<()> {
    let path = root.join(rel);
    let meta = path.symlink_metadata()?;
    if reparse(&meta) {
        if cfg!(target_os = "macos") && rel == PLUGINS && fs::read_link(path)? == Path::new(LINK) {
            return Ok(());
        }
        return Err(invalid());
    }
    if meta.is_file() && allowed_file(rel) {
        return Ok(());
    }
    if !meta.is_dir()
        || !(rel.is_empty()
            || matches!(
                rel,
                "FFmpeg"
                    | "VideoLAN"
                    | "tools"
                    | "tools/vlc"
                    | "tools/vlc/plugins"
                    | "Contents"
                    | "Contents/_CodeSignature"
                    | "Contents/Frameworks"
                    | "Contents/Frameworks/vlc"
                    | "Contents/Frameworks/vlc/plugins"
                    | "Contents/MacOS"
                    | "Contents/Helpers"
                    | "Contents/Resources"
                    | "Contents/Resources/FFmpeg"
                    | "Contents/Resources/VideoLAN"
            ))
    {
        return Err(invalid());
    }
    for child in fs::read_dir(path)? {
        let name = child?.file_name().into_string().map_err(|_| invalid())?;
        let next = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        check_tree(root, &next)?;
    }
    Ok(())
}

pub(super) fn verify(root: &Path, version: &str) -> io::Result<()> {
    let files = if cfg!(windows) {
        [
            "tools/ffmpeg.exe",
            "tools/ffprobe.exe",
            "tools/vlc/libvlc.dll",
            "tools/vlc/libvlccore.dll",
            "FFmpeg/README.txt",
            "VideoLAN/README.txt",
        ]
    } else {
        [
            "Contents/Helpers/ffmpeg",
            "Contents/Helpers/ffprobe",
            "Contents/Frameworks/libvlc.dylib",
            "Contents/Frameworks/libvlccore.dylib",
            "Contents/Info.plist",
            "Contents/Resources/plugins.dat",
        ]
    };
    for name in files.into_iter().chain([EXECUTABLE]) {
        plain_file(&root.join(name))?;
    }
    let plugins = if cfg!(windows) {
        "tools/vlc/plugins"
    } else {
        "Contents/Frameworks/vlc/plugins"
    };
    let suffix = if cfg!(windows) { "dll" } else { "dylib" };
    for module in ["vmem", "avcodec", "mp4", "mkv"] {
        plain_file(
            &root
                .join(plugins)
                .join(format!("lib{module}_plugin.{suffix}")),
        )?;
    }
    check_tree(root, "")?;
    verify_platform(root, version)
}

#[cfg(target_os = "macos")]
fn verify_platform(root: &Path, version: &str) -> io::Result<()> {
    use std::process::Command;
    let mut header = [0; 8];
    File::open(root.join(EXECUTABLE))?.read_exact(&mut header)?;
    let cpu = if cfg!(target_arch = "aarch64") { 12 } else { 7 };
    if header != [0xcf, 0xfa, 0xed, 0xfe, cpu, 0, 0, 1] {
        return Err(invalid());
    }
    for (field, expected) in [
        ("CFBundleIdentifier", "local.localvideolibrary.app"),
        ("CFBundleExecutable", "Frame"),
        ("CFBundleShortVersionString", version),
    ] {
        let v = Command::new("/usr/bin/plutil")
            .args(["-extract", field, "raw", "-o", "-"])
            .arg(root.join("Contents/Info.plist"))
            .output()?;
        if !v.status.success() || v.stdout.trim_ascii() != expected.as_bytes() {
            return Err(invalid());
        }
    }
    if !Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--deep"])
        .arg(root)
        .output()?
        .status
        .success()
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(windows)]
fn verify_platform(root: &Path, version: &str) -> io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    let exe = root.join(EXECUTABLE);
    let mut file = File::open(&exe)?;
    let mut dos = [0; 64];
    file.read_exact(&mut dos)?;
    if &dos[..2] != b"MZ" {
        return Err(invalid());
    }
    file.seek(io::SeekFrom::Start(
        u32::from_le_bytes(dos[60..].try_into().unwrap()) as u64,
    ))?;
    let mut pe = [0; 6];
    file.read_exact(&mut pe)?;
    if pe != *b"PE\0\0\x64\x86" {
        return Err(invalid());
    }
    let path: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
    // Read the version resource as data, without loading the new executable.
    let info = unsafe {
        let len = GetFileVersionInfoSizeW(path.as_ptr(), ptr::null_mut());
        if len == 0 || len > 4 * 1024 * 1024 {
            return Err(invalid());
        }
        let mut block = vec![0u8; len as usize];
        let mut result = ptr::null_mut();
        let mut size = 0;
        if GetFileVersionInfoW(path.as_ptr(), 0, len, block.as_mut_ptr().cast()) == 0
            || VerQueryValueW(
                block.as_ptr().cast(),
                [92, 0].as_ptr(),
                &mut result,
                &mut size,
            ) == 0
            || size < size_of::<VS_FIXEDFILEINFO>() as u32
            || result.is_null()
        {
            return Err(invalid());
        }
        result.cast::<VS_FIXEDFILEINFO>().read_unaligned()
    };
    let ms = info.dwProductVersionMS;
    if info.dwSignature != 0xfeef04bd
        || format!(
            "{}.{}.{}",
            ms >> 16,
            ms & 65535,
            info.dwProductVersionLS >> 16
        ) != version
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn verify_platform(_: &Path, _: &str) -> io::Result<()> {
    Err(invalid())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Cursor,
        path::PathBuf,
        sync::atomic::{AtomicU32, Ordering},
    };
    use zip::write::{SimpleFileOptions, ZipWriter};
    struct Dir(PathBuf);
    impl Dir {
        fn create() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "frame-test-{}-{}-Кино",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn zip_file(name: &str, link: bool) -> Cursor<Vec<u8>> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let opt = SimpleFileOptions::default();
        if link {
            zip.add_symlink(name, "../../../../other", opt).unwrap();
        } else {
            zip.start_file(name, opt).unwrap();
            zip.write_all(b"test").unwrap();
        }
        let mut archive = zip.finish().unwrap();
        archive.rewind().unwrap();
        archive
    }

    #[test]
    fn rejects_foreign_layouts_links_and_unsafe_names() {
        for n in [
            "../Frame.exe",
            "C:/Frame.exe",
            r"..\Frame.exe",
            "Frame.exe:other",
            "lib.so.",
            "a/./b",
            "/absolute",
        ] {
            assert!(!safe_name(n), "{n}");
        }
        let parent = Dir::create();
        for (i, (name, link)) in [
            (format!("{ROOT}/../outside"), false),
            ("other/Frame.exe".into(), false),
            (format!("{ROOT}/{EXECUTABLE}"), true),
            (format!("{ROOT}/{PLUGINS}"), true),
            (format!("{ROOT}/tools/extra.exe"), false),
        ]
        .into_iter()
        .enumerate()
        {
            let path = parent.0.join(i.to_string());
            fs::create_dir(&path).unwrap();
            assert!(unpack(zip_file(&name, link), &path).is_err(), "{name}");
            assert!(!path.join("outside").exists());
        }
    }

    #[test]
    fn corrupted_incomplete_oversized_and_cancelled_downloads_never_extract() {
        let valid = b"trusted";
        let a = Asset {
            id: 1,
            size: valid.len(),
            version: "9.9.9".to_owned(),
            sha256: Sha256::digest(valid).into(),
        };
        for data in [b"altered".as_slice(), b"cut", b"oversized"] {
            let dir = Dir::create();
            let err = receive_from(
                &a,
                &dir.0,
                |p| {
                    assert!(p <= 100);
                    Ok(())
                },
                |write| write(data),
            )
            .unwrap_err();
            if data.len() <= valid.len() {
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            }
            assert!(!dir.0.join(ROOT).exists());
        }
        let dir = Dir::create();
        assert!(
            receive_from(
                &a,
                &dir.0,
                |_| Err(io::Error::other("cancelled")),
                |write| write(valid)
            )
            .is_err()
        );
        assert!(!dir.0.join(ROOT).exists());
    }

    #[test]
    fn checks_digest_then_rejects_an_incomplete_application() {
        let archive = zip_file(&format!("{ROOT}/{EXECUTABLE}"), false).into_inner();
        let a = Asset {
            id: 1,
            size: archive.len(),
            version: "3.0.0".into(),
            sha256: Sha256::digest(&archive).into(),
        };
        let mut progress = Vec::new();
        let dir = Dir::create();
        let res = receive_from(
            &a,
            &dir.0,
            |p| {
                progress.push(p);
                Ok(())
            },
            |write| {
                for chunk in archive.chunks(13) {
                    write(chunk)?;
                }
                Ok(())
            },
        );
        assert!(res.is_err());
        assert!(progress.is_sorted() && progress.ends_with(&[100, 101]));
        assert!(dir.0.join(ROOT).join(EXECUTABLE).is_file());
    }

    #[test]
    fn never_replaces_unrelated_media_in_managed_directories() {
        let dir = Dir::create();
        let group = if cfg!(windows) {
            "tools"
        } else {
            "Contents/Helpers"
        };
        fs::create_dir_all(dir.0.join(group)).unwrap();
        let movie = dir.0.join(group).join("Личное видео.mp4");
        fs::write(&movie, b"preserve").unwrap();
        assert!(check_tree(&dir.0, group).is_err());
        assert_eq!(fs::read(movie).unwrap(), b"preserve");
    }

    #[test]
    fn checks_frame_package_for_this_architecture() {
        assert!(!super::super::asset_name().contains('/'));
        assert!(allowed_file(EXECUTABLE));
        // Packaging CI supplies the actual ZIP. Ordinary cargo test is offline
        // and doesn't need a packaged release or GitHub credentials.
        if let Some(path) = std::env::var_os("FRAME_TEST_ARCHIVE") {
            let dir = Dir::create();
            unpack(File::open(path).unwrap(), &dir.0).unwrap();
            let root = dir.0.join(ROOT);
            verify(&root, super::super::VERSION).unwrap();
            assert!(verify(&root, "9999.9999.9999").is_err());
            eprintln!(
                "Verified updater extraction, layout, CPU and version for {}",
                super::super::asset_name()
            );
        }
    }
}
