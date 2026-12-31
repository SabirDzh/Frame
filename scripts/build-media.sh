#!/usr/bin/env bash
# Build the two standalone, local-file-only Frame tools. Run from the repo root.
set -euo pipefail
arch=${1:?expected arm64, x86_64 or windows}
root="$PWD/target/media-tools"
out="$root/$arch"
sources="$root/sources"
mkdir -p "$sources" "$out"
digest() {
    if command -v shasum >/dev/null; then shasum -a 256 "$@"; else sha256sum "$@"; fi
}
recipe=$(digest "$0" | cut -d' ' -f1)
if [[ -f "$out/.recipe" && $(cat "$out/.recipe") == "$recipe" ]] && (cd "$out" && digest -c .checksums); then
    exit 0
fi
work=$(mktemp -d /tmp/frame-media.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
jobs=${JOBS:-$(getconf _NPROCESSORS_ONLN || echo 4)}
fetch() {
    local file="$sources/${1##*/}"
    if [[ ! -f "$file" ]]; then
        curl --fail --location --retry 3 --proto '=https' --proto-redir '=https' "$1" -o "$work/download"
        echo "$2  $work/download" | digest -c -
        mv "$work/download" "$file"
    fi
    echo "$2  $file" | digest -c -
    tar xf "$file" -C "$work"
}
suffix=
case "$arch" in
    arm64|x86_64)
        cpu=${arch/arm64/aarch64}
        host="$cpu-apple-darwin"
        export MACOSX_DEPLOYMENT_TARGET=11.0
        export CC=clang CFLAGS="-O2 -arch $arch" LDFLAGS="-arch $arch"
        ff=(--cc=clang --arch="$cpu" --target-os=darwin --extra-cflags="-arch $arch" --extra-ldflags="-arch $arch")
        if [[ $(uname -m) != "$arch" ]]; then ff+=(--enable-cross-compile); fi
        if [[ "$arch" == x86_64 ]] && ! command -v nasm >/dev/null; then ff+=(--disable-x86asm); fi
        ;;
    windows)
        host=x86_64-w64-mingw32
        suffix=.exe
        ff=(--enable-cross-compile --cross-prefix="$host-" --arch=x86_64 --target-os=mingw32 --extra-ldflags=-static)
        ;;
    *) exit 2 ;;
esac
fetch https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz 1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
fetch https://downloads.sourceforge.net/project/lame/lame/3.100/lame-3.100.tar.gz ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e
cd "$work/lame-3.100"
./configure --prefix="$work/local" --host="$host" --disable-shared --enable-static --disable-frontend --disable-decoder --disable-asm
make -j"$jobs" install
cd "$work/ffmpeg-9.1"
./configure "${ff[@]}" --extra-cflags="-I$work/local/include" --extra-ldflags="-L$work/local/lib" \
    --disable-network --disable-autodetect --disable-doc --disable-debug --disable-ffplay \
    --disable-protocols --enable-protocol=file --disable-demuxers --enable-demuxer=mov,matroska,avi,mpegts,flv,asf,mp3 \
    --disable-muxers --enable-muxer=image2,mp4,matroska,avi,mpegts,flv,asf,webm,mov,mp3 \
    --disable-encoders --enable-libmp3lame --enable-encoder=mjpeg,mpeg4,mpeg2video,wmv2,flv,libmp3lame \
    --disable-devices --enable-indev=lavfi --disable-filters \
    --enable-filter=color,scale,testsrc2,format,null,anull,aresample,aformat,trim,atrim,hflip,vflip,transpose,rotate,fps,buffer,buffersink,abuffer,abuffersink
make -j"$jobs" ffmpeg"$suffix" ffprobe"$suffix"
for tool in ffmpeg ffprobe; do
    if [[ "$arch" != windows ]]; then
        codesign --force -s - --timestamp=none "$tool"
        [[ $(lipo -archs "$tool") == "$arch" ]]
    fi
    cp "$tool$suffix" "$out/"
done
cat >"$out/README.txt" <<'NOTICE'
FFmpeg 9.1 (ffmpeg and ffprobe) with LAME 3.100 (libmp3lame), GNU LGPL 2.1 or later.
See COPYING.LGPLv2.1 and LICENSE.md. Both projects are used without source modifications.
FFmpeg: https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz
LAME: https://lame.sourceforge.io/ and https://downloads.sourceforge.net/project/lame/lame/3.100/lame-3.100.tar.gz
To rebuild or relink, run bash scripts/build-media.sh arm64, x86_64 or windows from the Frame sources.
NOTICE
cd "$out"
digest ffmpeg"$suffix" ffprobe"$suffix" README.txt >.checksums
echo "$recipe" >.recipe
