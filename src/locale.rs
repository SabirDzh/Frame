//! Application language for messages produced outside the Slint event loop.
use std::sync::atomic::{AtomicBool, Ordering};
static RUSSIAN: AtomicBool = AtomicBool::new(true);

pub fn set_russian(value: bool) {
    RUSSIAN.store(value, Ordering::Relaxed);
}

pub fn russian() -> bool {
    RUSSIAN.load(Ordering::Relaxed)
}

pub fn tr(ru: &'static str, en: &'static str) -> &'static str {
    if russian() { ru } else { en }
}

#[cfg(any(test, target_os = "macos"))]
fn is_russian(language: &str) -> bool {
    language
        .split(['-', '_'])
        .next()
        .is_some_and(|p| p.eq_ignore_ascii_case("ru"))
}

#[cfg(windows)]
pub fn system_russian() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // Primary LANGID, independent of the sublanguage and keyboard layout.
    unsafe { GetUserDefaultUILanguage() & 0x3ff == 0x19 }
}

#[cfg(target_os = "macos")]
pub fn system_russian() -> bool {
    use std::ffi::{CStr, c_char, c_void};
    type Ref = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> Ref;
        fn CFArrayGetCount(languages: Ref) -> isize;
        fn CFArrayGetValueAtIndex(languages: Ref, index: isize) -> Ref;
        fn CFStringGetCString(s: Ref, buf: *mut c_char, len: isize, encoding: u32) -> u8;
        fn CFRelease(value: Ref);
    }
    // Only the first preference counts. For example, French followed by
    // Russian must select English. CFArray owns the borrowed language string.
    unsafe {
        let list = CFLocaleCopyPreferredLanguages();
        if list.is_null() {
            return false;
        }
        let mut buf = [0; 128];
        let ru = CFArrayGetCount(list) > 0
            && CFStringGetCString(
                CFArrayGetValueAtIndex(list, 0),
                buf.as_mut_ptr(),
                buf.len() as isize,
                0x0800_0100,
            ) != 0
            && CStr::from_ptr(buf.as_ptr()).to_str().is_ok_and(is_russian);
        CFRelease(list);
        ru
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_russian_primary_language_uses_russian() {
        for name in ["ru", "RU-ru", "ru_KZ", "ru-Latn"] {
            assert!(is_russian(name));
        }
        for name in ["", "en", "en-GB", "uk-UA", "fr-RU", "tr", "rue", "zh-Hans"] {
            assert!(!is_russian(name));
        }
        let _ = system_russian();
    }
}
