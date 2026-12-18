pub use crate::db::SavedLibraryRoot;
use crate::db::valid_relative;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub type VolumeError = io::Error;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub volume_guid: String,
    pub serial_number: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeStatus {
    Available(PathBuf),
    Disconnected,
}

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(crate) fn check_local_path(path: &Path) -> io::Result<()> {
    platform::check_local(path)
}

pub fn local_drives() -> io::Result<Vec<PathBuf>> {
    platform::drives()
}

/// Check every component before following it, including on a second click
/// after the directory list was displayed.
pub fn local_directory(path: &Path) -> io::Result<PathBuf> {
    check_local_path(path)?;
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if matches!(part, std::path::Component::Prefix(_)) {
            continue;
        }
        let m = current.symlink_metadata()?;
        if !m.is_dir() || is_link(&m) {
            return Err(io::Error::other("Expected a local directory"));
        }
    }
    let canonical = path.canonicalize()?;
    platform::inspect(&canonical)?;
    Ok(canonical)
}

pub fn child_directories(path: &Path) -> io::Result<Vec<PathBuf>> {
    let base = local_directory(path)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(&base)?.flatten() {
        let child = entry.path();
        if entry
            .file_name()
            .to_str()
            .is_none_or(|s| s.starts_with('.'))
            || !child
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && !is_link(&m))
        {
            continue;
        }
        names.push(child);
    }
    names.sort_by_cached_key(|p| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    Ok(names)
}

pub fn inspect_volume(path: &Path) -> Result<VolumeInfo, VolumeError> {
    check_local_path(path)?;
    Ok(platform::inspect(&path.canonicalize()?)?.1)
}

/// Both paths have already been canonicalized and checked for containment.
/// Keep the physical UUIDs for saved roots, including roots under /Users.
pub(crate) fn same_library_volume(root: &Path, directory: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    if root == Path::new("/") {
        // Only the startup disk also hosts its paired Data volume at the
        // logical mount "/". A separately mounted disk keeps its own mount.
        return Ok(platform::inspect(directory)?.0 == root);
    }
    Ok(inspect_volume(directory)? == inspect_volume(root)?)
}

pub fn save_root(path: &Path) -> Result<SavedLibraryRoot, VolumeError> {
    check_local_path(path)?;
    let path = path.canonicalize()?;
    if !path.is_dir() {
        return Err(io::Error::other("Library root is not a directory"));
    }
    let (mount, info) = platform::inspect(&path)?;
    let relative = path
        .strip_prefix(&mount)
        .map_err(|_| io::Error::other("Root outside volume"))?;
    let relative_root = relative
        .components()
        .map(|c| {
            c.as_os_str()
                .to_str()
                .ok_or_else(|| io::Error::other("Path is not valid Unicode"))
        })
        .collect::<io::Result<Vec<_>>>()?
        .join("/");
    Ok(SavedLibraryRoot {
        volume_guid: info.volume_guid,
        volume_serial: info.serial_number,
        relative_root,
        label: path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Диск")
            .to_owned(),
    })
}

pub fn resolve_root_path(saved: &SavedLibraryRoot) -> VolumeStatus {
    if !saved.relative_root.is_empty() && !valid_relative(&saved.relative_root) {
        return VolumeStatus::Disconnected;
    }
    let Ok(mounts) = platform::mounts(&saved.volume_guid) else {
        return VolumeStatus::Disconnected;
    };
    resolve_from(saved, mounts, inspect_volume)
}

fn resolve_from(
    saved: &SavedLibraryRoot,
    mounts: Vec<PathBuf>,
    inspect: impl Fn(&Path) -> io::Result<VolumeInfo>,
) -> VolumeStatus {
    for mount in mounts {
        let Ok(mount) = mount.canonicalize() else {
            continue;
        };
        let mut root = mount.clone();
        let mut safe = true;
        for name in saved.relative_root.split('/').filter(|s| !s.is_empty()) {
            root.push(name);
            if !root
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && !is_link(&m))
            {
                safe = false;
                break;
            }
        }
        if !safe {
            continue;
        }
        let Ok(root) = root.canonicalize() else {
            continue;
        };
        if !root.starts_with(&mount) {
            continue;
        }
        let Ok(info) = inspect(&root) else { continue };
        if info.volume_guid.eq_ignore_ascii_case(&saved.volume_guid)
            && info.serial_number == saved.volume_serial
        {
            return VolumeStatus::Available(root);
        }
    }
    VolumeStatus::Disconnected
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Component, Prefix},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
        GetVolumePathNameW, GetVolumePathNamesForVolumeNameW,
    };

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut v: Vec<_> = path.as_os_str().encode_wide().collect();
        if v.contains(&0) {
            return Err(io::Error::other("NUL in path"));
        }
        v.push(0);
        Ok(v)
    }
    pub(super) fn drives() -> io::Result<Vec<PathBuf>> {
        let mask = unsafe { GetLogicalDrives() };
        Ok((0..26)
            .filter(|i| mask & (1 << i) != 0)
            .map(|index| PathBuf::from(format!("{}:\\", (b'A' + index) as char)))
            .filter(|p| check_local(p).is_ok())
            .collect())
    }
    fn text(v: &[u16]) -> OsString {
        OsString::from_wide(&v[..v.iter().position(|&n| n == 0).unwrap_or(v.len())])
    }
    pub(super) fn check_local(path: &Path) -> io::Result<()> {
        if let Some(Component::Prefix(prefix)) = path.components().next()
            && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind()
            && path.is_absolute()
        {
            let drive = [letter as u16, 58, 92, 0];
            // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK. Exclude network shares.
            if matches!(unsafe { GetDriveTypeW(drive.as_ptr()) }, 2 | 3 | 5 | 6) {
                return Ok(());
            }
        }
        Err(io::Error::other("Expected a local drive"))
    }

    pub(super) fn inspect(path: &Path) -> io::Result<(PathBuf, VolumeInfo)> {
        check_local(path)?;
        let input = wide(path)?;
        let mut mount = vec![0u16; 32768];
        let mut guid = [0u16; 64];
        let mut serial = 0;
        // Buffers remain live during each synchronous call. The mount point includes the trailing slash.
        unsafe {
            if GetVolumePathNameW(input.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0 {
                return Err(io::Error::last_os_error());
            }
            // A drive mount must be passed as X:\ to the volume manager. Leave all
            // file paths and mounted subdirectories in their original UTF-16 form.
            if mount[..4] == [92, 92, 63, 92] && mount[5..8] == [58, 92, 0] {
                mount.copy_within(4..8, 0);
            }
            if GetVolumeNameForVolumeMountPointW(
                mount.as_ptr(),
                guid.as_mut_ptr(),
                guid.len() as u32,
            ) == 0
                || GetVolumeInformationW(
                    mount.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    &mut serial,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let volume_guid = text(&guid)
            .into_string()
            .map_err(|_| io::Error::other("Invalid volume GUID"))?;
        Ok((
            PathBuf::from(text(&mount)).canonicalize()?,
            VolumeInfo {
                volume_guid,
                serial_number: serial,
            },
        ))
    }

    pub(super) fn mounts(guid: &str) -> io::Result<Vec<PathBuf>> {
        let id = guid
            .strip_prefix(r"\\?\Volume{")
            .and_then(|s| s.strip_suffix(r"}\"))
            .ok_or_else(|| io::Error::other("Invalid GUID prefix"))?;
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err(io::Error::other("Invalid GUID"));
        }
        let wide_guid = wide(Path::new(guid))?;
        let mut buffer = vec![0u16; 32768];
        let mut len = 0u32;
        // A GUID may have several drive letters or mounted directories (MULTI_SZ).
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(
                wide_guid.as_ptr(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut len,
            )
        };
        if ok != 0 {
            return Ok(buffer
                .split(|&v| v == 0)
                .take_while(|v| !v.is_empty())
                .map(|s| PathBuf::from(OsString::from_wide(s)))
                .filter(|p| check_local(p).is_ok())
                .collect());
        }
        let drives = unsafe { GetLogicalDrives() };
        let mut candidates = Vec::new();
        for index in 0..26 {
            if drives & (1 << index) == 0 {
                continue;
            }
            let drive = PathBuf::from(format!("{}:\\", (b'A' + index) as char));
            if check_local(&drive).is_ok()
                && inspect(&drive).is_ok_and(|(_, v)| v.volume_guid.eq_ignore_ascii_case(guid))
            {
                candidates.push(drive);
            }
        }
        Ok(candidates)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        ffi::{CString, OsStr, c_char},
        os::unix::ffi::OsStrExt,
    };

    // Darwin sys/mount.h, __DARWIN_STRUCT_STATFS64 and sys/attr.h, struct attrlist.
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct StatFs {
        block_size: u32,
        io_size: i32,
        counts: [u64; 5],
        fsid: [i32; 2],
        owner: u32,
        kind: u32,
        flags: u32,
        subtype: u32,
        fs_name: [u8; 16],
        mount: [u8; 1024],
        source: [u8; 1024],
        flags_ext: u32,
        reserved: [u32; 7],
    }
    #[repr(C)]
    struct AttrList {
        count: u16,
        reserved: u16,
        common: u32,
        volume: u32,
        dir: u32,
        file: u32,
        fork: u32,
    }
    unsafe extern "C" {
        #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
        fn statfs(path: *const c_char, buf: *mut StatFs) -> i32;
        #[cfg_attr(target_arch = "x86_64", link_name = "getfsstat$INODE64")]
        fn getfsstat(buf: *mut StatFs, size: i32, flags: i32) -> i32;
        fn getattrlist(
            path: *const c_char,
            attrs: *mut AttrList,
            out: *mut u8,
            len: usize,
            flags: u32,
        ) -> i32;
    }
    const LOCAL: u32 = 0x1000;
    const MNT_EXT_ROOT_DATA_VOL: u32 = 0x00000001;
    const NOWAIT: i32 = 2;
    fn c_path(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }
    fn name(stat: &StatFs) -> &Path {
        let end = stat
            .mount
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(stat.mount.len());
        Path::new(OsStr::from_bytes(&stat.mount[..end]))
    }
    fn uuid(mount: &Path) -> io::Result<VolumeInfo> {
        let c = c_path(mount)?;
        let mut attr = AttrList {
            count: 5,
            reserved: 0,
            common: 0,
            volume: 0x80000000 | 0x00040000,
            dir: 0,
            file: 0,
            fork: 0,
        };
        let mut result = [0u8; 20];
        // ATTR_VOL_INFO | ATTR_VOL_UUID yields a length followed by a 16-byte UUID.
        if unsafe { getattrlist(c.as_ptr(), &mut attr, result.as_mut_ptr(), result.len(), 0) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let bytes: [u8; 16] = result[4..].try_into().unwrap();
        if bytes == [0; 16] {
            return Err(io::Error::other("Volume has no persistent UUID"));
        }
        Ok(VolumeInfo {
            volume_guid: format!("{:032x}", u128::from_be_bytes(bytes)),
            serial_number: 0,
        })
    }
    pub(super) fn check_local(path: &Path) -> io::Result<()> {
        if !path.is_absolute() {
            return Err(io::Error::other("Expected an absolute local path"));
        }
        Ok(())
    }
    pub(super) fn inspect(path: &Path) -> io::Result<(PathBuf, VolumeInfo)> {
        let c = c_path(path)?;
        let mut stat: StatFs = unsafe { std::mem::zeroed() };
        if unsafe { statfs(c.as_ptr(), &mut stat) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.flags & LOCAL == 0 {
            return Err(io::Error::other("Remote volume"));
        }
        let mount = name(&stat);
        let info = uuid(mount)?;
        // APFS presents the system Data volume via firmlinks such as /Users.
        let logical = if stat.flags_ext & MNT_EXT_ROOT_DATA_VOL != 0 && !path.starts_with(mount) {
            Path::new("/")
        } else {
            mount
        };
        Ok((logical.to_path_buf(), info))
    }
    pub(super) fn drives() -> io::Result<Vec<PathBuf>> {
        let mut drives = vec![PathBuf::from("/")];
        for stat in filesystems()? {
            let path = name(&stat);
            if stat.flags & LOCAL != 0 && path.parent() == Some(Path::new("/Volumes")) {
                drives.push(path.to_path_buf());
            }
        }
        Ok(drives)
    }
    fn filesystems() -> io::Result<Vec<StatFs>> {
        let n = unsafe { getfsstat(std::ptr::null_mut(), 0, NOWAIT) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = vec![unsafe { std::mem::zeroed::<StatFs>() }; n as usize + 8];
        let count = unsafe {
            getfsstat(
                list.as_mut_ptr(),
                std::mem::size_of_val(list.as_slice()) as i32,
                NOWAIT,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        list.truncate(count as usize);
        Ok(list)
    }
    pub(super) fn mounts(guid: &str) -> io::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for stat in filesystems()?.iter().filter(|s| s.flags & LOCAL != 0) {
            let path = name(stat);
            if uuid(path).is_ok_and(|vol| vol.volume_guid == guid) {
                if stat.flags_ext & MNT_EXT_ROOT_DATA_VOL != 0 {
                    paths.push(PathBuf::from("/"));
                }
                paths.push(path.to_path_buf());
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn volume_remount_finds_new_mount_instead_of_old_letter() {
        let base = std::env::temp_dir().join(format!("lvl-remount-{}", std::process::id()));
        let old = base.join("E");
        let new = base.join("F");
        for mount in [&old, &new] {
            fs::create_dir_all(mount.join("Movies")).unwrap();
        }
        let saved = SavedLibraryRoot {
            volume_guid: "original".into(),
            volume_serial: 42,
            relative_root: "Movies".into(),
            label: "E".into(),
        };
        let status = resolve_from(&saved, vec![old, new.clone()], |p| {
            Ok(VolumeInfo {
                volume_guid: if p.starts_with(new.canonicalize()?) {
                    "original"
                } else {
                    "replacement"
                }
                .into(),
                serial_number: 42,
            })
        });
        assert_eq!(
            status,
            VolumeStatus::Available(new.join("Movies").canonicalize().unwrap())
        );
        fs::remove_dir_all(base).unwrap();
    }
}
