use std::{env, path::PathBuf, process::Command};

fn main() {
    slint_build::compile("src/ui/app.slint").expect("failed to compile src/ui/app.slint");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources();
    }
}

fn windows_resources() {
    println!("cargo:rerun-if-changed=assets/Kadr.ico");
    println!("cargo:rerun-if-changed=assets/Kadr.rc");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let msvc = env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc";
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(if msvc {
        "Kadr.res"
    } else {
        "Kadr.o"
    });
    let mut compiler = if msvc {
        let mut rc = Command::new("rc.exe");
        rc.args(["/nologo", "/fo"])
            .arg(&output)
            .arg("assets/Kadr.rc");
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
            "assets/Kadr.rc",
            "-o",
        ])
        .arg(&output);
        rc
    };
    let status = compiler
        .status()
        .expect("Windows resource compiler required (rc.exe or windres)");
    assert!(status.success(), "failed to compile assets/Kadr.rc");
    println!("cargo:rustc-link-arg-bins={}", output.display());
}
