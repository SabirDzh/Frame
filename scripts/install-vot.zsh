#!/bin/zsh
# Optional VOT helper, installed for the current Frame user only.
set -eu -o pipefail
umask 077
case "$(uname -m)" in
    arm64)
        name=vot-darwin-arm64
        archive_hash=01ed469ff86dbcaa30f6e1091b89f71432fe5929dfe4fc2035c8e3a18d5fa882
        exe_hash=4fac5e08089e56f8b86ab8269f854be70a6a330d33d4e5b73526a09aa31f14c5
        ;;
    x86_64)
        name=vot-darwin-x64
        archive_hash=e2d03e65a5915e9b422632f4c9174db1a28c4f521439645e06abef85a5e93ac3
        exe_hash=130a9b67a437a0303e178097a3db9b022edebd6167df19647e1bff1a30b6fb9b
        ;;
    *) echo "Unsupported CPU" >&2; exit 1 ;;
esac
base="$HOME/Library/Application Support/LocalVideoLibrary"
[[ $(uname -s) == Darwin && -d "$base" && ! -L "$base" && -O "$base" ]] || {
    echo "Start Frame on this Mac first." >&2
    exit 1
}
dest="$base/vot-cli-2.2.0"
if [[ -e "$dest" || -L "$dest" ]]; then
    [[ -f "$dest" && ! -L "$dest" && -x "$dest" && $(/usr/bin/shasum -a 256 < "$dest") == "$exe_hash  -" ]] || {
        echo "Refusing to overwrite an existing file at $dest" >&2
        exit 1
    }
    echo "vot-cli 2.2.0 already verified"
    exit 0
fi
temp=$(/usr/bin/mktemp -d "$base/.vot-XXXXXXXX")
cleanup() {
    cd "$base"
    if [[ -f "$temp/release.tar.gz" ]]; then unlink "$temp/release.tar.gz"; fi
    if [[ -f "$temp/cli" ]]; then unlink "$temp/cli"; fi
    rmdir "$temp"
}
trap cleanup EXIT
/usr/bin/curl -q --proto '=https' --proto-redir '=https' --fail --silent --show-error --location \
    --connect-timeout 10 --max-time 180 --max-filesize 40000000 \
    "https://github.com/FOSWLY/vot-cli/releases/download/2.2.0/$name.tar.gz" -o "$temp/release.tar.gz"
cd "$temp"
echo "$archive_hash  release.tar.gz" | /usr/bin/shasum -a 256 -c -
/usr/bin/tar -xOzf release.tar.gz "$name" > cli
echo "$exe_hash  cli" | /usr/bin/shasum -a 256 -c -
chmod 700 cli
ln cli "$dest"
cd "$base"
echo "Installed $dest"
