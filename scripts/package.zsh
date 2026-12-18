#!/bin/zsh
# Run in the project directory on macOS, with a prebuilt Windows release,
# the approved local runtimes and the matching third-party license files.
set -eu -o pipefail
out=${1:?output directory}
notices=${2:?license directory with FFmpeg and VideoLAN subdirectories}
case ${3:-all} in
    all) architectures=(arm64 x86_64) ;;
    arm64|x86_64) architectures=("$3") ;;
    *) echo "Expected arm64, x86_64 or all" >&2; exit 2 ;;
esac
mkdir -p "$out" target
stage=$(mktemp -d "$PWD/target/Frame.XXXXXX")
echo "Packaging in $stage"
for group in FFmpeg VideoLAN; do test -f "$notices/$group/README.txt"; done
for module in equalizer compressor; do
    test -f "target/libvlc/macos/vlc/plugins/lib${module}_plugin.dylib"
    if [[ ${3:-all} == all ]]; then test -f "target/libvlc/windows/tools/vlc/plugins/lib${module}_plugin.dll"; fi
done

copy_slice() {
    local src=$1 dest=$2 arch=$3
    if [[ $(lipo -archs "$src") == "$arch" ]]; then
        cp "$src" "$dest"
    else
        lipo "$src" -thin "$arch" -output "$dest"
    fi
    [[ $(lipo -archs "$dest") == "$arch" ]]
}

for arch in "${architectures[@]}"; do
    triple="${arch/arm64/aarch64}-apple-darwin"
    args=(--target "$triple")
    binary="target/$triple/release/local-video-library"
    if [[ $(uname -m) == "$arch" ]]; then
        args=()
        binary=target/release/local-video-library
    fi
    app="$stage/$arch/Frame.app"
    contents="$app/Contents"
    mkdir -p "$contents"/{MacOS,Helpers,Frameworks/vlc/plugins,Resources}
    cp assets/Info.plist "$contents/"
    cp assets/Frame.icns "$contents/Resources/"
    cp -R "$notices/FFmpeg" "$notices/VideoLAN" "$contents/Resources/"
    for helper in ffmpeg ffprobe; do
        copy_slice "target/media-tools/macos/$helper" "$contents/Helpers/$helper" "$arch"
        codesign --verify "$contents/Helpers/$helper" || codesign -s - --timestamp=none "$contents/Helpers/$helper"
    done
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
    FRAME_VLC_CACHE="$contents/Resources/plugins.dat" CARGO_TARGET_DIR="$PWD/target" \
        RUSTFLAGS="--remap-path-prefix=$HOME=/build -C strip=symbols" \
        cargo build --frozen --release "${args[@]}"
    copy_slice "$binary" "$contents/MacOS/Frame" "$arch"
    codesign --force -s - --timestamp=none "$app"
    codesign --verify --strict --deep --verbose=1 "$app"
    ditto -c -k --norsrc --keepParent "$app" "$out/Frame-macOS-$arch.zip"
done

[[ ${3:-all} == all ]] || exit 0
win="$stage/Frame"
mkdir -p "$win/tools"
cp target/x86_64-pc-windows-gnu/release/local-video-library.exe "$win/Frame.exe"
cp target/media-tools/windows/ff{mpeg,probe}.exe "$win/tools/"
ditto target/libvlc/windows/tools/vlc "$win/tools/vlc"
cp -R "$notices/FFmpeg" "$notices/VideoLAN" "$win/"
ditto -c -k --norsrc --keepParent "$win" "$out/Frame-Windows-x64.zip"
