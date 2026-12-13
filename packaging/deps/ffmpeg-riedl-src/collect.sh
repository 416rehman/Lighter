#!/bin/sh
# Collects the source of every library Martin Riedl's build script compiles into the macOS
# FFmpeg builds Lighter bundles (GPLv3 §6 corresponding source, docs/DISTRIBUTION.md §5.7).
# The build script of the pinned commit downloads each library's release archive by the
# version in its version/ folder; this fetches the same archives. x264 is taken at the commit
# its moving master pointed to when the pinned builds were made (2026-07-02), and rav1e's
# Rust dependencies are vendored from its Cargo.lock.
#
# Usage: collect.sh <inputs dir> <output dir>; runs in the digest-pinned Ubuntu image
# recipe.toml names, with network.
set -eu

inputs=$1
out=$2
x264_commit=0480cb05fa188d37ae87e8f4fd8f1aea3711f7ee
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl cargo xz-utils >/dev/null
echo "collecting with: $(curl --version | head -1), $(cargo --version)"

work=/tmp/riedl
rm -rf "$work"
mkdir -p "$work"
tar xzf "$inputs"/build-script-*.tar.gz -C "$work"
cd "$work"/build-script
mkdir -p "$out"
index="$out/SOURCES.txt"
{
    echo "Library sources of Martin Riedl's macOS FFmpeg builds (build script $(basename "$1"/build-script-*.tar.gz .tar.gz))."
    echo "<folder>/<file>  SHA-256  downloaded from"
    echo
} >"$index"

fetch() { # <folder> <file> <url>...
    folder=$1
    file=$2
    shift 2
    mkdir -p "$out/$folder"
    for url in "$@"; do
        if curl -fsSL --retry 5 --retry-all-errors -o "$out/$folder/$file" "$url"; then
            echo "$folder/$file  $(sha256sum "$out/$folder/$file" | cut -d' ' -f1)  $url" >>"$index"
            return 0
        fi
        echo "$url failed; trying the next address" >&2
    done
    echo "could not download $folder/$file" >&2
    return 1
}

# The libraries build.sh links into ffmpeg (the build tools nasm, cmake, ninja and pkg-config,
# the commented-out libiconv and the optional DeckLink SDK are not part of it). FFmpeg's own
# release archive is a [[source]] of its own.
for lib in zlib openssl libxml2 fribidi freetype fontconfig harfbuzz sdl libbluray snappy srt libvmaf \
    libass libklvanc libogg zimg zvbi aom dav1d openh264 openjpeg rav1e svt-av1 vpx vvenc libwebp x265 lame \
    opus libvorbis libtheora; do
    VERSION=$(cat "version/$lib")
    VERSION_WITHOUT_PATCH=$(echo "$VERSION" | cut -d. -f1-2)
    # Every `download <url> <name>` line of the library's script, the fallbacks after the first.
    lines=$(grep -E '^[[:space:]]*download https?://' "script/build-$lib.sh")
    file=$(printf '%s\n' "$lines" | head -1 | awk '{ print $3 }' | tr -d '"')
    urls=$(printf '%s\n' "$lines" | awk '{ print $2 }' | sed -e "s/\$VERSION_WITHOUT_PATCH/$VERSION_WITHOUT_PATCH/g" -e "s/\$VERSION/$VERSION/g")
    # shellcheck disable=SC2086 # one argument per address
    fetch "$lib" "$lib-$VERSION-$file" $urls
done
fetch x264 "x264-$x264_commit.tar.gz" \
    "https://code.videolan.org/videolan/x264/-/archive/$x264_commit/x264-$x264_commit.tar.gz"

# rav1e is Rust: its crates are part of the static library linked into ffmpeg.
rav1e_version=$(cat version/rav1e)
mkdir -p "$work/rav1e"
tar xzf "$out/rav1e/rav1e-$rav1e_version-rav1e.tar.gz" -C "$work/rav1e"
cd "$work"/rav1e/rav1e-*
CARGO_HOME="$work/cargo-home" cargo vendor --locked --versioned-dirs "$out/rav1e/vendor" >/dev/null
echo "rav1e/vendor  the crates of rav1e $rav1e_version's Cargo.lock (cargo vendor --locked)" >>"$index"
rm -rf "$work"
