#!/bin/zsh
# No arguments: rebuild the installed Mac application. With arguments: export
# release archives from the approved runtimes without changing /Applications.
set -eu -o pipefail
# Keep the script's EXIT handler active when errexit fires inside a function.
setopt POSIX_TRAPS

stage=
cleanup() {
    [[ -n "$stage" ]] || return 0
    rm -rf -- "$stage"
    # Launch Services may index a hidden bundle under /Applications and
    # keep its path even after the staging directory has disappeared.
    local registry=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    if [[ ${stage:t} == .frame-build.* && -x "$registry" ]]; then
        "$registry" -u "$stage/Frame.app" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

build_and_sign() {
    local app=$1 arch=$2 cache=$3
    local triple="${arch/arm64/aarch64}-apple-darwin"
    local binary="target/$triple/release/local-video-library"
    local -a args=(--target "$triple")
    if [[ $(uname -m) == "$arch" ]]; then
        args=()
        binary=target/release/local-video-library
    fi
    # The original runtime had no MP3 encoder. Ship the same restricted
    # tools in local installs and release archives, never a system binary.
    bash scripts/build-media.sh "$arch"
    local media="target/media-tools/$arch"
    for helper in ffmpeg ffprobe; do
        copy_slice "$media/$helper" "$app/Contents/Helpers/$helper" "$arch"
        codesign --verify "$app/Contents/Helpers/$helper"
    done
    cp "$media/README.txt" "$app/Contents/Resources/FFmpeg/"
    cp assets/Info.plist "$app/Contents/"
    cp assets/Frame.icns "$app/Contents/Resources/"
    FRAME_VLC_CACHE="$cache" CARGO_TARGET_DIR="$PWD/target" \
        RUSTFLAGS="--remap-path-prefix=$HOME=/build -C strip=symbols" \
        zsh scripts/skia-cargo.zsh "$arch" build --release "${args[@]}"
    copy_slice "$binary" "$app/Contents/MacOS/Frame" "$arch"
    # Frame ships no Swift runtime. Reject a binary that would fail at launch
    # before the signature check, even when cross-compiling the Intel slice.
    local libraries
    libraries=$(otool -L "$app/Contents/MacOS/Frame")
    if [[ "$libraries" == *'@rpath/libswift'* ]]; then
        echo "Unresolved Swift compatibility library in Frame ($arch). Check MACOSX_DEPLOYMENT_TARGET." >&2
        exit 1
    fi
    codesign --force -s - --timestamp=none "$app"
    codesign --verify --strict --deep --verbose=1 "$app"
}

copy_slice() {
    local src=$1 dest=$2 arch=$3
    if [[ $(lipo -archs "$src") == "$arch" ]]; then
        cp "$src" "$dest"
    else
        lipo "$src" -thin "$arch" -output "$dest"
    fi
    [[ $(lipo -archs "$dest") == "$arch" ]]
}

require_closed() {
    if pgrep -xf "$1/Contents/MacOS/Frame( .*)?" >/dev/null; then
        echo "Close Frame before updating $1." >&2
        exit 1
    fi
}

if (( $# == 0 )); then
    installed=/Applications/Frame.app
    arch=$(uname -m)
    if [[ ! -d "$installed" || -L "$installed" ||
          $(plutil -extract CFBundleIdentifier raw -o - "$installed/Contents/Info.plist") != local.localvideolibrary.app ||
          $(lipo -archs "$installed/Contents/MacOS/Frame") != "$arch" ]]; then
        echo "Expected an installed $arch build of Frame at $installed." >&2
        exit 1
    fi
    require_closed "$installed"
    codesign --verify --strict --deep "$installed"
    original=$(stat -f '%d:%i' "$installed")
    # Keep the matching signed runtime, licenses and plug-in index together.
    # A private directory alongside the application guarantees a same-volume swap.
    stage=$(mktemp -d "${installed:h}/.frame-build.XXXXXX")
    app="$stage/Frame.app"
    ditto "$installed" "$app"
    build_and_sign "$app" "$arch" "$installed/Contents/Resources/plugins.dat"
    require_closed "$installed"
    [[ $(stat -f '%d:%i' "$installed") == "$original" ]] || {
        echo "Frame changed during the build. Run again." >&2
        exit 1
    }
    # Exchange the complete, verified bundles atomically. On failure the
    # original stays installed. On success the old bundle is in our stage.
    swift - "$app" "$installed" <<'SWIFT'
import Darwin
let args = CommandLine.arguments
if renamex_np(args[1], args[2], UInt32(RENAME_SWAP)) != 0 {
    perror("Cannot replace Frame")
    exit(1)
}
SWIFT
    echo "Updated $installed"
    exit 0
fi

out=${1:?output directory}
notices=${2:?license directory with FFmpeg and VideoLAN subdirectories}
case ${3:-all} in
    all) architectures=(arm64 x86_64) ;;
    arm64|x86_64) architectures=("$3") ;;
    *) echo "Expected arm64, x86_64 or all" >&2; exit 2 ;;
esac
mkdir -p "$out" target
stage=$(mktemp -d "${TMPDIR:-/tmp}/frame-package.XXXXXX")
echo "Packaging in $stage"
for group in FFmpeg VideoLAN; do test -f "$notices/$group/README.txt"; done
for module in equalizer compressor; do
    test -f "target/libvlc/macos/vlc/plugins/lib${module}_plugin.dylib"
    if [[ ${3:-all} == all ]]; then test -f "target/libvlc/windows/tools/vlc/plugins/lib${module}_plugin.dll"; fi
done

for arch in "${architectures[@]}"; do
    triple="${arch/arm64/aarch64}-apple-darwin"
    app="$stage/$arch/Frame.app"
    contents="$app/Contents"
    mkdir -p "$contents"/{MacOS,Helpers,Frameworks/vlc/plugins,Resources}
    cp -R "$notices/FFmpeg" "$notices/VideoLAN" "$contents/Resources/"
    # SSE2 is x86-specific. A missing slice anywhere else is a packaging error.
    for lib in target/libvlc/macos/{,vlc/plugins/}*.dylib; do
        if [[ "$arch" == arm64 && "${lib:t}" == libi420_rgb_sse2_plugin.dylib ]]; then continue; fi
        copy_slice "$lib" "$contents/Frameworks/${lib#target/libvlc/macos/}" "$arch"
    done
    # Generate the index with this slice's own LibVLC, outside the user's
    # profile. Only ship the index and its reference bytes, never the generator.
    fw="$contents/Frameworks"
    cache="$fw/vlc/plugins/plugins.dat"
    mkdir -p "$stage/cache-home-$arch"
    rustc --edition 2024 --target "$triple" -L "native=$fw" -C "link-arg=-Wl,-rpath,$fw" \
        scripts/vlc_cache.rs -o "$stage/cachegen-$arch"
    env -u VLC_PLUGIN_PATH HOME="$stage/cache-home-$arch" "$stage/cachegen-$arch"
    test -s "$cache"
    for lib in "$fw"/vlc/plugins/*.dylib; do LC_ALL=C grep -aFq "${lib:t}" "$cache"; done
    # macOS signs data in Resources. LibVLC expects the index next to the
    # plug-ins, so use a fixed, relocatable link within this signed bundle.
    mv "$cache" "$contents/Resources/plugins.dat"
    ln -s ../../../Resources/plugins.dat "$cache"
    build_and_sign "$app" "$arch" "$contents/Resources/plugins.dat"
    ditto -c -k --norsrc --keepParent "$app" "$out/Frame-macOS-$arch.zip"
done

[[ ${3:-all} == all ]] || exit 0
win="$stage/Frame"
mkdir -p "$win/tools"
cp target/x86_64-pc-windows-gnu/release/local-video-library.exe "$win/Frame.exe"
bash scripts/build-media.sh windows
cp target/media-tools/windows/ff{mpeg,probe}.exe "$win/tools/"
ditto target/libvlc/windows/tools/vlc "$win/tools/vlc"
cp -R "$notices/FFmpeg" "$notices/VideoLAN" "$win/"
cp target/media-tools/windows/README.txt "$win/FFmpeg/"
ditto -c -k --norsrc --keepParent "$win" "$out/Frame-Windows-x64.zip"
