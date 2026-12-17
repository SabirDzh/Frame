use std::path::Path;

// Applied to descendants only. An explicitly chosen folder remains a valid root.
// Match path components, never substrings of a title or a user's folder.
pub(super) fn skip_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let is = |names: &[&str]| names.iter().any(|s| name.eq_ignore_ascii_case(s));
    if is(&[
        ".git",
        ".hg",
        ".svn",
        "node_modules",
        ".pnpm-store",
        "__pycache__",
        ".rustup",
        ".Spotlight-V100",
        ".fseventsd",
        ".DocumentRevisions-V100",
        ".TemporaryItems",
        ".Trashes",
        ".Trash",
        "System Volume Information",
        "$RECYCLE.BIN",
        "$Extend",
    ]) {
        return true;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let in_dir = |s: &str| {
        parent
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(s))
    };
    if (in_dir(".cargo") && is(&["registry", "git"]))
        || (in_dir(".npm") && is(&["_cacache", "_npx"]))
        || (in_dir("Library")
            && is(&[
                "Caches",
                "Logs",
                "Developer",
                "Frameworks",
                "Preferences",
                "Saved Application State",
            ]))
        || (in_dir("Local")
            && is(&["Temp", "D3DSCache"])
            && parent
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n.eq_ignore_ascii_case("AppData")))
    {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        if matches!(
            path.to_str(),
            Some(
                "/System"
                    | "/Volumes"
                    | "/dev"
                    | "/Network"
                    | "/net"
                    | "/private/var"
                    | "/private/etc"
                    | "/private/tmp"
                    | "/bin"
                    | "/sbin"
                    | "/usr/bin"
                    | "/usr/sbin"
                    | "/usr/lib"
                    | "/usr/libexec"
                    | "/usr/share"
                    | "/Library/Apple"
                    | "/Library/Updates"
                    | "/Library/Extensions"
            )
        ) {
            return true;
        }
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("app") || e.eq_ignore_ascii_case("framework"))
        {
            return true;
        }
    }
    #[cfg(windows)]
    {
        if (parent.parent().is_none() || in_dir("Windows.old")) && windows_volume_metadata(name) {
            return true;
        }
        if in_dir("ProgramData") && is(&["Package Cache", "USOShared", "USOPrivate"]) {
            return true;
        }
        if in_dir("Windows")
            && is(&["INetCache", "Explorer", "WebCache"])
            && parent
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n.eq_ignore_ascii_case("Microsoft"))
        {
            return true;
        }
    }
    false
}

#[cfg(any(windows, test))]
fn windows_volume_metadata(name: &str) -> bool {
    [
        "Windows",
        "Program Files",
        "Program Files (x86)",
        "$Windows.~BT",
        "$Windows.~WS",
        "$WinREAgent",
        "Config.Msi",
        "PerfLogs",
        "Recovery",
        "RECYCLER",
    ]
    .iter()
    .any(|s| name.eq_ignore_ascii_case(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_system_names_only() {
        assert!(windows_volume_metadata("WINDOWS"));
        assert!(windows_volume_metadata("Program Files (x86)"));
        assert!(!windows_volume_metadata("Windows tutorials"));
        assert!(!windows_volume_metadata("Windows.old"));
        for name in [
            "Movies",
            "Videos",
            "Documents",
            "Downloads",
            "Кино",
            "Desktop",
            "Library",
            "AppData",
        ] {
            assert!(!windows_volume_metadata(name));
            assert!(!skip_dir(&Path::new("root").join(name)));
        }
        #[cfg(windows)]
        {
            assert!(skip_dir(Path::new(r"\\?\C:\Windows")));
            assert!(skip_dir(Path::new(r"D:\Program Files")));
            assert!(!skip_dir(Path::new(r"D:\Movies\Windows")));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(skip_dir(Path::new("/System")));
            assert!(skip_dir(Path::new("/Applications/Photos.app")));
            assert!(!skip_dir(Path::new("/Users/person/Movies/System")));
            assert!(!skip_dir(Path::new(
                "/Users/person/Library/Messages/Attachments"
            )));
        }
    }
}
