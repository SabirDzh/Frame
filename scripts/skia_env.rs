//! Validate actual Cargo build-script environment for the wrapped macOS build.
pub fn verify() -> Result<(), &'static str> {
    for key in [
        "FORCE_SKIA_BUILD",
        "FORCE_SKIA_BINARIES_DOWNLOAD",
        "SKIA_SOURCE_DIR",
        "SKIA_LIBRARY_SEARCH_PATH",
        "SKIA_DEBUG",
        "DOCS_RS",
    ] {
        if std::env::var_os(key).is_some() {
            return Err("Unapproved Skia environment override; clear Cargo [env] before release");
        }
    }
    let url = std::env::var("SKIA_BINARIES_URL").map_err(|_| "Use scripts/skia-cargo.zsh")?;
    if std::env::var("FRAME_PINNED_SKIA_URL").as_ref() != Ok(&url)
        || !url.starts_with("file:///tmp/frame-skia.")
        || !url.ends_with("/skia-binaries-{key}.tar.gz")
    {
        return Err("Unapproved Skia source; use scripts/skia-cargo.zsh");
    }
    Ok(())
}
