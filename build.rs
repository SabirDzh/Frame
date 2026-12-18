use std::{env, path::PathBuf, process::Command};

fn main() {
    slint_build::compile_with_config(
        "src/ui/app.slint",
        slint_build::CompilerConfiguration::new()
            .with_bundled_translations("src/ui/lang")
            .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )
    .expect("failed to compile src/ui/app.slint");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources();
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Only the packager supplies a cache, generated from the matching
        // thin LibVLC slice. Local development works without a VLC installation.
        println!("cargo:rerun-if-env-changed=FRAME_VLC_CACHE");
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("plugins.dat");
        if let Some(cache) = env::var_os("FRAME_VLC_CACHE").map(PathBuf::from) {
            println!("cargo:rerun-if-changed={}", cache.display());
            let size = std::fs::copy(cache, out).expect("copy packaged VLC index");
            assert!((1..=1_048_576).contains(&size));
        } else {
            std::fs::write(out, []).expect("initialize empty VLC index");
        }
    }
}

fn windows_resources() {
    println!("cargo:rerun-if-changed=assets/Frame.ico");
    println!("cargo:rerun-if-changed=assets/Frame.rc");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc";
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(if msvc {
        "Frame.res"
    } else {
        "Frame.o"
    });
    let mut compiler = if msvc {
        let mut rc = Command::new("rc.exe");
        rc.args(["/nologo", "/fo"])
            .arg(&output)
            .arg("assets/Frame.rc");
        rc
    } else {
        let name = if env::var("HOST") == env::var("TARGET") {
            "windres"
        } else {
            "x86_64-w64-mingw32-windres"
        };
        let mut rc = Command::new(env::var_os("WINDRES").unwrap_or_else(|| name.into()));
        // LLVM windres can drop #pragma code_page during preprocessing.
        rc.args([
            "--codepage=65001",
            "-O",
            "coff",
            "-i",
            "assets/Frame.rc",
            "-o",
        ])
        .arg(&output);
        rc
    };
    let status = compiler
        .status()
        .expect("Windows resource compiler required (rc.exe or windres)");
    assert!(status.success(), "failed to compile assets/Frame.rc");
    println!("cargo:rustc-link-arg-bins={}", output.display());
}
