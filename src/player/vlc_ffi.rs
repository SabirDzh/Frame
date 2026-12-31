//! LibVLC 3.0.24 calls from sdk/include/vlc/{libvlc,libvlc_media,
//! libvlc_media_player}.h and a small set of version-pinned core functions
//! for the compressor (see Filters).
//! Load from the private runtime directory, never PATH or the input directory.
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[repr(C)]
pub struct Instance {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct Media {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct Player {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct Description {
    pub id: c_int,
    pub name: *mut c_char,
    pub next: *mut Self,
}
#[repr(C)]
pub struct ChapterDescription {
    pub time_offset: i64,
    pub duration: i64,
    pub name: *mut c_char,
}
pub type Opaque = *mut c_void;
type Setup = unsafe extern "C" fn(
    *mut Opaque,
    *mut c_char,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
    *mut c_uint,
) -> c_uint;
type Cleanup = unsafe extern "C" fn(Opaque);
type Lock = unsafe extern "C" fn(Opaque, *mut Opaque) -> Opaque;
type Unlock = unsafe extern "C" fn(Opaque, Opaque, *const Opaque);
type Display = unsafe extern "C" fn(Opaque, Opaque);

pub const PLAYING: c_int = 3;
pub const PAUSED: c_int = 4;
pub const ENDED: c_int = 6;
pub const ERROR: c_int = 7;

macro_rules! bindings {
    ($($(#[$attr:meta])* $name:ident($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        pub struct Api {
            pub filters: Option<Filters>,
            pub voice_available: bool,
            #[cfg(target_os = "macos")]
            pub cached_plugins: bool,
            $($(#[$attr])* pub $name:unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+
        }
        impl Api {
            fn load()->io::Result<Self>{
                let dir = runtime_dir()?;
                let core=loader::load(&dir, "libvlccore")?;
                let handle=loader::load(&dir, "libvlc")?;
                let plugins=dir.join(if cfg!(windows) { "plugins" } else { "vlc/plugins" });
                let installed = |name| plugins.join(format!("lib{name}_plugin.{}", std::env::consts::DLL_EXTENSION))
                    .symlink_metadata().is_ok_and(|m| m.is_file() && !crate::volume::is_link(&m));
                // Each exported function is resolved once. The loaded modules
                // stay resident until process exit, including during callbacks.
                let api=Self {
                    filters: if installed("compressor") { Filters::load(core).ok() } else { None },
                    voice_available: installed("equalizer"),
                    #[cfg(target_os = "macos")]
                    cached_plugins: packaged_cache_matches(
                        &dir,
                        include_bytes!(concat!(env!("OUT_DIR"), "/plugins.dat")),
                    ),
                    $($(#[$attr])* $name:unsafe{
                        std::mem::transmute::<Opaque,unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                            loader::symbol(handle,CStr::from_bytes_with_nul(concat!("libvlc_",stringify!($name),"\0").as_bytes()).unwrap())?
                        )
                    },)+
                };
                let ptr=unsafe{(api.get_version)()};
                if ptr.is_null() || unsafe{CStr::from_ptr(ptr)}.to_bytes().split(|b|*b==b' ').next()!=Some(b"3.0.24") {
                    return Err(io::Error::other("Требуется LibVLC 3.0.24"));
                }
                Ok(api)
            }
        }
    };
}

#[cfg(test)]
type AudioPlay = unsafe extern "C" fn(Opaque, *const c_void, c_uint, i64);
#[cfg(test)]
type AudioTime = Option<unsafe extern "C" fn(Opaque, i64)>;

bindings! {
    get_version()->*const c_char;
    new(c_int,*const *const c_char)->*mut Instance;
    release(*mut Instance);
    media_new_location(*mut Instance,*const c_char)->*mut Media;
    media_add_option(*mut Media,*const c_char);
    media_release(*mut Media);
    media_player_new(*mut Instance)->*mut Player;
    media_player_release(*mut Player);
    media_player_set_media(*mut Player,*mut Media);
    media_player_play(*mut Player)->c_int;
    media_player_stop(*mut Player);
    media_player_set_pause(*mut Player,c_int);
    media_player_next_frame(*mut Player);
    media_player_get_fps(*mut Player)->f32;
    media_player_get_state(*mut Player)->c_int;
    media_player_get_length(*mut Player)->i64;
    media_player_get_time(*mut Player)->i64;
    media_player_set_time(*mut Player,i64);
    media_player_get_full_chapter_descriptions(*mut Player,c_int,*mut *mut *mut ChapterDescription)->c_int;
    chapter_descriptions_release(*mut *mut ChapterDescription,c_uint);
    media_player_get_rate(*mut Player)->f32;
    media_player_set_rate(*mut Player,f32)->c_int;
    audio_set_volume(*mut Player,c_int)->c_int;
    audio_get_volume(*mut Player)->c_int;
    audio_equalizer_new()->Opaque;
    audio_equalizer_release(Opaque);
    audio_equalizer_set_amp_at_index(Opaque, f32, c_uint)->c_int;
    audio_equalizer_set_preamp(Opaque, f32)->c_int;
    media_player_set_equalizer(*mut Player, Opaque)->c_int;
    #[cfg(test)]
    audio_set_callbacks(*mut Player,AudioPlay,AudioTime,AudioTime,AudioTime,Option<unsafe extern "C" fn(Opaque)>,Opaque);
    #[cfg(test)]
    audio_set_format(*mut Player,*const c_char,c_uint,c_uint);
    audio_get_track_description(*mut Player)->*mut Description;
    audio_get_track(*mut Player)->c_int;
    audio_set_track(*mut Player,c_int)->c_int;
    video_get_spu_description(*mut Player)->*mut Description;
    video_get_size(*mut Player,c_uint,*mut c_uint,*mut c_uint)->c_int;
    video_get_spu(*mut Player)->c_int;
    video_set_spu(*mut Player,c_int)->c_int;
    track_description_list_release(*mut Description);
    video_set_callbacks(*mut Player,Lock,Option<Unlock>,Display,Opaque);
    video_set_format_callbacks(*mut Player,Setup,Cleanup);
}

pub fn api() -> io::Result<&'static Api> {
    #[cfg(target_os = "macos")]
    PLAYBACK_REQUESTED.store(true, Ordering::Relaxed);
    shared_api()
}

fn shared_api() -> io::Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| Api::load().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|s| io::Error::other(s.clone()))
}

#[cfg(target_os = "macos")]
static PLAYBACK_REQUESTED: AtomicBool = AtomicBool::new(false);

// VLC's index saves discovery time, but the first dlopen of each module in a
// fresh bundle still runs on the playback path. Prepare only the private
// modules used for common local files and vmem, including format probes.
#[cfg(target_os = "macos")]
#[rustfmt::skip]
const PLAYBACK_PLUGINS: &[&str] = &[
    "avcodec", "mp4", "faad", "swscale", "freetype", "vmem",
    "console_logger", "memory_keystore", "auhal", "filesystem", "prefetch",
    "cache_read", "skiptags", "dav1d", "theora", "aom", "g711", "lpcm",
    "float_mixer", "scaletempo", "samplerate", "i420_nv12", "i420_rgb",
    #[cfg(target_arch = "x86_64")]
    "i420_rgb_sse2",
    "grey_yuv", "yuy2_i422", "yuy2_i420", "i422_yuy2", "i420_yuy2",
    "i422_i420", "yuvp", "mkv", "opus",
];

#[cfg(target_os = "macos")]
fn visit_playback_plugins(dir: &Path, stop: &AtomicBool, mut visit: impl FnMut(&str)) {
    for &name in PLAYBACK_PLUGINS {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let file = dir.join(format!("lib{name}_plugin.dylib"));
        if file.symlink_metadata().is_ok_and(|m| m.is_file()) {
            visit(name);
        }
    }
}

/// One pass for the first connected library. Never create a player, request
/// an audio device or read a media file. Playback can proceed at any point.
#[cfg(target_os = "macos")]
pub fn prepare_playback() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("playback-prepare".into())
            .spawn(|| {
                if !PLAYBACK_REQUESTED.load(Ordering::Relaxed) {
                    super::video_toolbox::prepare();
                }
                if PLAYBACK_REQUESTED.load(Ordering::Relaxed)
                    || !shared_api().is_ok_and(|api| api.cached_plugins)
                {
                    return;
                }
                let Ok(dir) = runtime_dir() else { return };
                let plugins = dir.join("vlc/plugins");
                visit_playback_plugins(&plugins, &PLAYBACK_REQUESTED, |name| {
                    // Best effort. VLC still selects and opens its own modules.
                    let _ = loader::prepare_plugin(&plugins, name);
                });
            });
    });
}

fn runtime_dir() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let bin = exe
        .parent()
        .ok_or_else(|| io::Error::other("Нет папки приложения"))?;
    #[cfg(target_os = "macos")]
    let dir = bin
        .parent()
        .ok_or_else(|| io::Error::other("Нет пакета приложения"))?
        .join("Frameworks");
    #[cfg(windows)]
    let dir = bin.join("tools/vlc");
    #[cfg(debug_assertions)]
    let dir = if dir.is_dir() {
        dir
    } else {
        let base = std::env::var_os("LVL_TEST_VLC")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("target/libvlc")
                    .join(std::env::consts::OS)
            });
        if cfg!(windows) {
            base.join("tools/vlc")
        } else {
            base
        }
    };
    if std::env::var_os("VLC_PLUGIN_PATH").is_some_and(|p| !p.is_empty()) {
        return Err(io::Error::other("Отключите внешние модули VLC_PLUGIN_PATH"));
    }
    let dir = crate::volume::local_directory(&dir)?;
    let plugins = if cfg!(windows) {
        dir.join("plugins")
    } else {
        dir.join("vlc/plugins")
    };
    if plugins.canonicalize()? != plugins {
        return Err(io::Error::other("Некорректная папка модулей VLC"));
    }
    for file in ["libvlc", "libvlccore"] {
        let path = dir.join(format!("{file}.{}", std::env::consts::DLL_EXTENSION));
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || crate::volume::is_link(&meta) {
            return Err(io::Error::other("Неверный файл LibVLC"));
        }
    }
    Ok(dir)
}

// Do not give VLC an arbitrary index from the filesystem. If the read-only
// copy is absent or mismatched, retain the original local discovery path.
#[cfg(target_os = "macos")]
fn packaged_cache_matches(frameworks: &Path, expected: &[u8]) -> bool {
    let Some(contents) = frameworks.parent() else {
        return false;
    };
    let resources = contents.join("Resources");
    let link = frameworks.join("vlc/plugins/plugins.dat");
    !expected.is_empty()
        && link
            .read_link()
            .is_ok_and(|p| p == Path::new("../../../Resources/plugins.dat"))
        && resources.symlink_metadata().is_ok_and(|m| m.is_dir())
        && cache_matches(&resources.join("plugins.dat"), expected)
}

#[cfg(target_os = "macos")]
fn cache_matches(path: &Path, expected: &[u8]) -> bool {
    use std::{io::Read, os::unix::fs::MetadataExt};
    if expected.is_empty()
        || !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64 && m.nlink() == 1)
    {
        return false;
    }
    let mut bytes = Vec::with_capacity(expected.len());
    std::fs::File::open(path)
        .and_then(|f| f.take(expected.len() as u64 + 1).read_to_end(&mut bytes))
        .is_ok()
        && bytes == expected
}

#[cfg(target_os = "macos")]
#[test]
fn playback_warmup_skips_links_unknown_plugins_and_yields_to_playback() {
    use std::{
        fs,
        os::unix::fs::symlink,
        sync::atomic::{AtomicBool, Ordering},
    };
    let tmp = crate::common::Temp::new();
    let dir = tmp.path();
    let file = |name: &str| dir.join(format!("lib{name}_plugin.dylib"));
    for name in ["mp4", "avcodec", "swscale", "other"] {
        fs::write(file(name), []).unwrap();
    }
    symlink(file("other"), file("vmem")).unwrap();
    fs::create_dir(file("faad")).unwrap();
    let playing = AtomicBool::new(false);
    let mut names = Vec::new();
    visit_playback_plugins(dir, &playing, |name| names.push(name.to_owned()));
    names.sort();
    assert_eq!(names, ["avcodec", "mp4", "swscale"]);
    let mut prepared = 0;
    visit_playback_plugins(dir, &playing, |_| {
        prepared += 1;
        playing.store(true, Ordering::Relaxed);
    });
    assert_eq!(prepared, 1);
    visit_playback_plugins(dir, &playing, |_| panic!("playback already started"));
}

#[cfg(target_os = "macos")]
#[test]
fn playback_warmup_loads_the_packaged_modules_before_opening_a_file() {
    if include_bytes!(concat!(env!("OUT_DIR"), "/plugins.dat")).is_empty() {
        return;
    }
    let plugins = runtime_dir().unwrap().join("vlc/plugins");
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut count = 0;
    assert!(shared_api().unwrap().cached_plugins);
    visit_playback_plugins(&plugins, &stop, |name| {
        loader::prepare_plugin(&plugins, name).unwrap();
        count += 1;
    });
    assert_eq!(count, PLAYBACK_PLUGINS.len());
}

#[cfg(target_os = "macos")]
#[test]
fn only_the_matching_packaged_index_is_used() {
    let expected = include_bytes!(concat!(env!("OUT_DIR"), "/plugins.dat"));
    if !expected.is_empty() {
        let dir = runtime_dir().unwrap();
        assert!(packaged_cache_matches(&dir, expected));
        assert!(api().unwrap().cached_plugins);
    }
    let path = std::env::temp_dir().join(format!("frame-cache-test-{}", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    std::io::Write::write_all(&mut file, b"expected").unwrap();
    drop(file);
    assert!(cache_matches(&path, b"expected"));
    assert!(!cache_matches(&path, b"mismatch"));
    assert!(!cache_matches(&path, b""));
    std::fs::remove_file(&path).unwrap();
    assert!(!cache_matches(&path, b"expected"));
}

#[cfg(target_os = "macos")]
mod loader {
    use super::*;
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> Opaque;
        fn dlclose(lib: Opaque) -> c_int;
        fn dlsym(lib: Opaque, symbol: *const c_char) -> Opaque;
        fn dlerror() -> *const c_char;
    }
    fn error() -> io::Error {
        let why = unsafe { dlerror() };
        if why.is_null() {
            io::Error::other("Ошибка загрузки LibVLC")
        } else {
            io::Error::other(unsafe { CStr::from_ptr(why) }.to_string_lossy().to_string())
        }
    }
    pub fn load(dir: &Path, lib: &str) -> io::Result<Opaque> {
        let path = CString::new(dir.join(format!("{lib}.dylib")).as_os_str().as_bytes())?;
        // RTLD_NOW | RTLD_LOCAL. The second library refers to the first via @rpath.
        let handle = unsafe { dlopen(path.as_ptr(), 2 | 4) };
        if handle.is_null() {
            return Err(error());
        }
        Ok(handle)
    }
    pub(super) fn prepare_plugin(dir: &Path, name: &str) -> io::Result<()> {
        let handle = load(dir, &format!("lib{name}_plugin"))?;
        // SAFETY: release exactly the reference we just acquired. We retain
        // no symbols, and any concurrent VLC load owns its own reference.
        if unsafe { dlclose(handle) } != 0 {
            return Err(error());
        }
        Ok(())
    }
    pub fn symbol(lib: Opaque, name: &CStr) -> io::Result<Opaque> {
        let p = unsafe { dlsym(lib, name.as_ptr()) };
        if p.is_null() { Err(error()) } else { Ok(p) }
    }
}

#[cfg(windows)]
mod loader {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: Opaque, flags: u32) -> Opaque;
        fn GetProcAddress(lib: Opaque, name: *const c_char) -> Opaque;
    }
    pub fn load(dir: &Path, lib: &str) -> io::Result<Opaque> {
        let path: Vec<u16> = dir
            .join(format!("{lib}.dll"))
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
        let handle = unsafe { LoadLibraryExW(path.as_ptr(), std::ptr::null_mut(), 0x100 | 0x800) };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(handle)
        }
    }
    pub fn symbol(lib: Opaque, name: &CStr) -> io::Result<Opaque> {
        let p = unsafe { GetProcAddress(lib, name.as_ptr()) };
        if p.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(p)
        }
    }
}

// VLC 3.0.24 exposes only the equalizer in libvlc. The exported VLC core
// plugin ABI lets us also attach the bundled compressor to an existing aout.
// Pinned to this release: include/vlc_{common,objects,variables}.h,
// lib/media_player_internal.h (player starts with VLC_COMMON_MEMBERS).
#[repr(C)]
union Value {
    integer: i64,
    pointer: Opaque,
}
#[repr(C)]
struct Children {
    kind: c_int,
    count: c_int,
    values: *const Value,
}
pub struct Filters {
    children: unsafe extern "C" fn(Opaque) -> *mut Children,
    release: unsafe extern "C" fn(*mut Children),
    kind: unsafe extern "C" fn(Opaque, *const c_char) -> c_int,
    set: unsafe extern "C" fn(Opaque, *const c_char, c_int, Value) -> c_int,
}

impl Filters {
    fn load(core: Opaque) -> io::Result<Self> {
        macro_rules! function {
            ($name:expr, $ty:ty) => {{
                let ptr = loader::symbol(core, $name)?;
                // SAFETY: signatures from the pinned VLC 3 headers. The
                // loader retains libvlccore for the lifetime of the program.
                unsafe { std::mem::transmute::<Opaque, $ty>(ptr) }
            }};
        }
        Ok(Self {
            children: function!(
                c"vlc_list_children",
                unsafe extern "C" fn(Opaque) -> *mut Children
            ),
            release: function!(c"vlc_list_release", unsafe extern "C" fn(*mut Children)),
            kind: function!(
                c"var_Type",
                unsafe extern "C" fn(Opaque, *const c_char) -> c_int
            ),
            set: function!(
                c"var_SetChecked",
                unsafe extern "C" fn(Opaque, *const c_char, c_int, Value) -> c_int
            ),
        })
    }

    pub unsafe fn compress(&self, player: *mut Player, voice: bool) -> bool {
        const STRING: i32 = 0x40;
        let name = c"audio-filter".as_ptr();
        let chain = if voice {
            c"equalizer:compressor"
        } else {
            c"compressor"
        };
        let apply = |object| unsafe {
            (self.set)(
                object,
                name,
                STRING,
                Value {
                    pointer: chain.as_ptr().cast_mut().cast(),
                },
            ) == 0
        };
        // SAFETY: caller owns a live player. VLC's list holds references to its
        // children until release. Use the same filter variable on player and
        // current output as libvlc_media_player_set_equalizer does, including
        // inheritance by outputs created later after switching tracks.
        unsafe {
            let children = (self.children)(player.cast());
            if children.is_null() {
                return false;
            }
            let mut ok = apply(player.cast());
            for i in 0..(*children).count {
                let child = (*(*children).values.add(i as usize)).pointer;
                if (self.kind)(child, name) & 0xf0 == STRING {
                    ok &= apply(child);
                }
            }
            (self.release)(children);
            ok
        }
    }
}
