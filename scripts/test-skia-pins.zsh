#!/bin/zsh
# Offline release-boundary regression: a same-size bogus archive must fail
# before Cargo is invoked, on both supported Mac targets. Never use live URLs.
set -eu -o pipefail
setopt POSIX_TRAPS
umask 077
here=${0:A:h}
stage=$(/usr/bin/mktemp -d "${TMPDIR:-/tmp}/frame-skia-test.XXXXXXXX")
trap '/bin/rm -rf -- "$stage"' EXIT
export FRAME_TEST_CARGO_MARKER="$stage/cargo-ran"
/bin/mkdir "$stage/bin"
cat > "$stage/bin/cargo" <<'STUB'
#!/bin/sh
: > "$FRAME_TEST_CARGO_MARKER"
exit 0
STUB
/bin/chmod 700 "$stage/bin/cargo"
original_path=$PATH
export PATH="$stage/bin:$PATH"
for arch size in arm64 4966886 x86_64 5446232; do
    /usr/sbin/mkfile -n "$size" "$stage/invalid-$arch.tar.gz"
    if FRAME_SKIA_ARCHIVE="$stage/invalid-$arch.tar.gz" \
        zsh "$here/skia-cargo.zsh" "$arch" build --release >"$stage/$arch.log" 2>&1; then
        echo "Accepted unverified Skia archive ($arch)" >&2
        exit 1
    fi
    [[ ! -e "$FRAME_TEST_CARGO_MARKER" ]]
    # Distinguish an actual rejected hash from a broken command or wrong size.
    /usr/bin/grep -q 'FAILED' "$stage/$arch.log"
done
echo '2 Skia release pin regression cases passed'

# Exercise the exact build-script guard under a real Cargo [env] force override.
# This synthetic crate has no dependencies and uses isolated Cargo config.
export PATH="$original_path" CARGO_HOME="$stage/cargo-home"
fixture="$stage/override"
/bin/mkdir -p "$fixture/.cargo" "$fixture/src" "$CARGO_HOME"
/bin/cp "$here/skia_env.rs" "$fixture/skia_env.rs"
cat > "$fixture/Cargo.toml" <<'MANIFEST'
[package]
name = "frame-skia-override-regression"
version = "0.0.0"
edition = "2024"
[workspace]
MANIFEST
printf '%s\n' 'fn main() {}' > "$fixture/src/main.rs"
printf '%s\n' 'mod skia_env; fn main() { skia_env::verify().expect("verified Skia release build"); }' > "$fixture/build.rs"
cat > "$fixture/.cargo/config.toml" <<'CONFIG'
[env]
SKIA_BINARIES_URL = { value = "file:///unapproved/archive.tar.gz", force = true }
FRAME_PINNED_SKIA_URL = { value = "file:///unapproved/archive.tar.gz", force = true }
CONFIG
cd "$fixture"
unset FORCE_SKIA_BUILD FORCE_SKIA_BINARIES_DOWNLOAD SKIA_SOURCE_DIR SKIA_LIBRARY_SEARCH_PATH SKIA_DEBUG DOCS_RS
url='file:///tmp/frame-skia.synthetic/skia-binaries-{key}.tar.gz'
typeset -a config=(--config "env.SKIA_BINARIES_URL.value='$url'" --config "env.SKIA_BINARIES_URL.force=true" --config "env.FRAME_PINNED_SKIA_URL.value='$url'" --config "env.FRAME_PINNED_SKIA_URL.force=true")
# The higher-precedence URL succeeds despite force=true in project config.
cargo build --offline --quiet "${config[@]}"
cat >> "$fixture/.cargo/config.toml" <<'CONFIG'
SKIA_SOURCE_DIR = { value = "/unapproved/source", force = true }
SKIA_LIBRARY_SEARCH_PATH = { value = "/unapproved/lib", force = true }
CONFIG
# Distinct target dir ensures the fixture build-script guard actually reruns.
if cargo build --offline --quiet --target-dir "$fixture/guard2" "${config[@]}" >"$stage/override.log" 2>&1; then
    echo 'Accepted alternate Skia source/library path from Cargo config' >&2
    exit 1
fi
/usr/bin/grep -q 'Unapproved Skia environment override' "$stage/override.log"
# The upstream docs.rs branch bypasses binary linking too. Exercise it
# independently of alternate source/library settings, not as the same failure.
cat > "$fixture/.cargo/config.toml" <<'CONFIG'
[env]
DOCS_RS = { value = "1", force = true }
CONFIG
if cargo build --offline --quiet --target-dir "$fixture/guard3" "${config[@]}" >"$stage/docs.log" 2>&1; then
    echo 'Accepted docs.rs build override from Cargo config' >&2
    exit 1
fi
/usr/bin/grep -q 'Unapproved Skia environment override' "$stage/docs.log"
echo '3 Cargo forced-env regression cases passed'
