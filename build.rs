use std::{env, path::PathBuf, process::Command};

#[cfg(feature = "frame-pinned-skia")]
#[path = "scripts/skia_env.rs"]
mod skia_env;

fn main() {
    #[cfg(feature = "frame-pinned-skia")]
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Cargo's forced [env] config is visible here even though the release
        // wrapper cleared its shell environment. Never link an alternate Skia.
        for key in [
            "SKIA_BINARIES_URL",
            "FRAME_PINNED_SKIA_URL",
            "FORCE_SKIA_BUILD",
            "FORCE_SKIA_BINARIES_DOWNLOAD",
            "SKIA_SOURCE_DIR",
            "SKIA_LIBRARY_SEARCH_PATH",
            "SKIA_DEBUG",
            "DOCS_RS",
        ] {
            println!("cargo:rerun-if-env-changed={key}");
        }
        skia_env::verify().expect("verified Skia release build");
    }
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
        video_toolbox();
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

// Build the system framework bridge for the target slice, including Intel
// releases built on Apple Silicon. No Xcode tools are needed for Windows.
fn video_toolbox() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        _ => panic!("unsupported Mac architecture"),
    };
    let mut objects = Vec::new();
    for (dir, bridge) in [
        ("player", "video_toolbox"),
        ("player", "av_tracks"),
        ("updates", "signature"),
        ("translation", "keychain"),
    ] {
        let source = format!("src/{dir}/{bridge}.m");
        let object = out.join(format!("{bridge}.o"));
        println!("cargo:rerun-if-changed={source}");
        let result = Command::new("xcrun")
            .args([
                "--sdk",
                "macosx",
                "clang",
                "-arch",
                arch,
                "-mmacosx-version-min=11.0",
                "-O3",
                "-fobjc-arc",
                "-fblocks",
                "-Wno-deprecated-declarations",
                "-c",
            ])
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .status()
            .expect("compile AVFoundation bridge");
        assert!(result.success(), "failed to compile {source}");
        objects.push(object);
    }
    assert!(
        Command::new("xcrun")
            .args(["libtool", "-static", "-o"])
            .arg(out.join("libframe_video.a"))
            .args(objects)
            .status()
            .expect("archive VideoToolbox bridge")
            .success()
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=frame_video");
    for framework in [
        "AVFoundation",
        "Foundation",
        "Security",
        "CoreMedia",
        "CoreVideo",
        "CoreImage",
        "Metal",
        "CoreGraphics",
        "VideoToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
