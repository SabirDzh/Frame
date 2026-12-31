#!/bin/zsh
# Sign a single finished release locally. No upload or private key in CI.
set -eu -o pipefail
umask 077
version=${1:?version, for example 1.5.0}
archive=${2:?final Frame release zip}
name=${archive:t}
case "$name" in
    Frame-macOS-arm64.zip|Frame-macOS-x86_64.zip|Frame-Windows-x64.zip) ;;
    *) echo "Unexpected Frame archive name" >&2; exit 1 ;;
esac
[[ "$version" =~ '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' && -f "$archive" && ! -L "$archive" ]]
keydir="$HOME/Library/Application Support/FrameReleaseSigning"
key="$keydir/updates.pem"
[[ -O "$keydir" && ! -L "$keydir" && -O "$key" && -f "$key" && ! -L "$key" &&
   $(stat -f %Lp "$keydir") == 700 && $(stat -f %Lp "$key") == 600 ]]
tmp=$(mktemp -d "${archive:h}/.sign.XXXXXXXX")
cleanup() {
    for f in "$tmp"/{pub,manifest,sig}; do if [[ -f "$f" ]]; then unlink "$f"; fi; done
    rmdir "$tmp"
}
trap cleanup EXIT
/usr/bin/openssl rsa -in "$key" -RSAPublicKey_out -outform DER 2>/dev/null | /usr/bin/xxd -p > "$tmp/pub"
cmp "${0:A:h:h}/assets/update-key.hex" "$tmp/pub"
digest=$(/usr/bin/shasum -a 256 < "$archive" | cut -d ' ' -f1)
size=$(stat -f %z "$archive")
[[ $size -gt 0 && $size -le 134217728 ]]
printf 'FRAME-UPDATE-V1\n%s\n%s\n%s\n%s\n' "$name" "$version" "$size" "$digest" > "$tmp/manifest"
/usr/bin/openssl dgst -sha256 -sign "$key" -out "$tmp/sig" "$tmp/manifest"
[[ $(stat -f %z "$tmp/sig") == 384 ]]
ln "$tmp/sig" "$archive.sig"
echo "Verified key and signed $name for $version"
