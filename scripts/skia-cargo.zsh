#!/bin/zsh
# Verify the existing Skia crate's external binary, which Cargo.lock does not
# cover. Digests pinned from the upstream 0.157.0 release asset metadata;
# trust-on-first-use, not an independently authenticated publisher signature.
set -eu -o pipefail
setopt POSIX_TRAPS
umask 077
arch=${1:?architecture (arm64 or x86_64)}
shift
case "$arch" in
    arm64)
        triple=aarch64-apple-darwin
        digest=808235933b0d522b1e6cc9c2a1899d040c276bda6a7c1d9d9e5ba2c6b79d1c44
        size=4966886
        ;;
    x86_64)
        triple=x86_64-apple-darwin
        digest=ba2ce54f1b7db0a17f5f8f1c77fe6665287e7585d549974c84e98776d5d3058f
        size=5446232
        ;;
    *) echo "Unsupported Skia target: $arch" >&2; exit 1 ;;
esac
version=0.157.0
name="skia-binaries-30669978c3f39a73e8a7-$triple-ganesh-gl-jpegd-jpege-metal-pdf.tar.gz"
stage=$(/usr/bin/mktemp -d /tmp/frame-skia.XXXXXXXX)
trap '/bin/rm -rf -- "$stage"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
archive="$stage/$name"
if [[ -n ${FRAME_SKIA_ARCHIVE:-} ]]; then
    # An explicitly provided local archive can be used completely offline.
    # Never fall back to the network after a failed validation.
    [[ -f "$FRAME_SKIA_ARCHIVE" && ! -L "$FRAME_SKIA_ARCHIVE" ]] || exit 1
    /bin/cp -- "$FRAME_SKIA_ARCHIVE" "$archive"
else
    /usr/bin/curl -q --fail --silent --show-error --location \
        --proto '=https' --proto-redir '=https' --connect-timeout 10 \
        --max-time 120 --max-filesize "$size" \
        "https://github.com/rust-skia/skia-binaries/releases/download/$version/$name" -o "$archive"
fi
[[ $(/usr/bin/stat -f %z "$archive") == "$size" ]]
printf '%s  %s\n' "$digest" "$archive" | /usr/bin/shasum -a 256 -c -
# Preserve the expected archive key in the URL template. If Cargo changes
# features, architecture or Skia version, the requested local file won't
# exist; no-compile makes that a hard error instead of an online fallback.
unset FORCE_SKIA_BUILD FORCE_SKIA_BINARIES_DOWNLOAD SKIA_SOURCE_DIR SKIA_LIBRARY_SEARCH_PATH SKIA_DEBUG DOCS_RS
# A new private path on every invocation also invalidates a prior unpinned
# Skia build's Cargo env fingerprint; do not silently reuse the old linkage.
url="file://$stage/skia-binaries-{key}.tar.gz"
export SKIA_BINARIES_URL="$url" FRAME_PINNED_SKIA_URL="$url"
# CLI configs override project and user [env] force=true. The actual Frame
# build script also checks for alternate Skia source/library overrides after
# Cargo has applied its configuration (not merely the shell's environment).
# The private /tmp path is generated here and contains no TOML metacharacters.
typeset -a config=(
    --config "env.SKIA_BINARIES_URL.value='$url'" --config "env.SKIA_BINARIES_URL.force=true"
    --config "env.FRAME_PINNED_SKIA_URL.value='$url'" --config "env.FRAME_PINNED_SKIA_URL.force=true"
)
# Check the actual Cargo [env] before compiling any project dependency. Cargo
# reads the configuration from this working directory, including project and
# user config, even when --manifest-path points to the small isolated probe.
# The probe has no dependencies, uses only the same guard as build.rs, and its
# outputs/lockfile stay in the private staging directory.
probe="$stage/probe"
/bin/mkdir -p "$probe/src"
/bin/cp "${0:A:h}/skia_env.rs" "$probe/skia_env.rs"
cat > "$probe/Cargo.toml" <<'MANIFEST'
[package]
name = "frame-skia-preflight"
version = "0.0.0"
edition = "2024"
[workspace]
MANIFEST
printf '%s\n' 'fn main() {}' > "$probe/src/main.rs"
printf '%s\n' 'mod skia_env; fn main() { skia_env::verify().expect("verified Skia release build"); }' > "$probe/build.rs"
cargo build --offline --quiet --manifest-path "$probe/Cargo.toml" --target-dir "$probe/target" "${config[@]}"
# Cargo's lock and offline mode still guard the ordinary crate dependencies.
# Put Cargo's feature flags before any test-harness `--` arguments.
action=${1:?cargo command}
shift
case "$action" in build|test|check|run) ;; *) exit 1 ;; esac
# Do not let caller-provided --config replace the guarded environment.
for arg in "$@"; do
    [[ "$arg" != --config && "$arg" != --config=* ]] || exit 1
done
cargo "$action" --frozen --features frame-pinned-skia "${config[@]}" "$@"
