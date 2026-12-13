#!/bin/sh
# Static qpdf for macOS 12.0 and later, one architecture per run (TARGET = aarch64-apple-darwin
# or x86_64-apple-darwin); `package-macos` joins the two with lipo (docs/DISTRIBUTION.md
# §4.2.1). zlib and libjpeg-turbo are linked in statically; only libc++ and libSystem come from
# /usr/lib. Crypto is qpdf's native implementation. Runs on a macOS host with Xcode's clang
# and CMake, offline.
#
# Usage: build-macos.sh <inputs dir> <output dir>
# Environment: TARGET, SOURCE_DATE_EPOCH, JOBS (set by `cargo xtask deps build`).
# shellcheck disable=SC2086 # $common and $loads are lists of words
set -eu

inputs=$1
out=$2
case "${TARGET:?}" in
    aarch64-apple-darwin) arch=arm64 ;;
    x86_64-apple-darwin) arch=x86_64 ;;
    *) echo "build-macos.sh builds the Apple targets, not $TARGET" >&2; exit 1 ;;
esac
work=$(mktemp -d "${TMPDIR:-/tmp}/qpdf-build.XXXXXX")
prefix=$work/prefix
jobs=${JOBS:-$(sysctl -n hw.ncpu)}
mkdir -p "$prefix"
cd "$work"
tar xzf "$inputs/zlib-1.4.tar.gz"
tar xzf "$inputs/libjpeg-turbo-3.2.1.tar.gz"
tar xzf "$inputs/qpdf-12.4.3.tar.gz"

export MACOSX_DEPLOYMENT_TARGET=12.0
export ZERO_AR_DATE=1
flags="-O2 -ffile-prefix-map=$work=."
export CFLAGS="$flags"
export CXXFLAGS="$flags"
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig"
export PKG_CONFIG_PATH=""

common="-DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=$prefix -DCMAKE_INSTALL_LIBDIR=lib
    -DCMAKE_PREFIX_PATH=$prefix -DCMAKE_FIND_ROOT_PATH=$prefix -DCMAKE_OSX_ARCHITECTURES=$arch
    -DCMAKE_OSX_DEPLOYMENT_TARGET=12.0"

cmake -S zlib-1.4 -B build-zlib $common -DZLIB_BUILD_SHARED=OFF -DZLIB_BUILD_STATIC=ON -DZLIB_BUILD_TESTING=OFF
cmake --build build-zlib -j "$jobs"
cmake --install build-zlib

cmake -S libjpeg-turbo-3.2.1 -B build-jpeg $common -DENABLE_SHARED=OFF -DENABLE_STATIC=ON \
    -DWITH_TURBOJPEG=OFF -DWITH_SIMD=OFF -DWITH_TOOLS=OFF -DWITH_TESTS=OFF \
    -DBUILD="$(date -u -r "$SOURCE_DATE_EPOCH" +%Y%m%d)"
cmake --build build-jpeg -j "$jobs"
cmake --install build-jpeg

# The system zlib must not be found first: name ours explicitly.
cmake -S qpdf-12.4.3 -B build-qpdf $common -DBUILD_SHARED_LIBS=OFF -DBUILD_STATIC_LIBS=ON \
    -DUSE_IMPLICIT_CRYPTO=OFF -DREQUIRE_CRYPTO_NATIVE=ON -DSTATIC_JPEG=ON \
    -DBUILD_DOC=OFF -DINSTALL_EXAMPLES=OFF \
    -DZLIB_H_PATH="$prefix/include" -DZLIB_LIB_PATH="$prefix/lib/libz.a" \
    -DLIBJPEG_H_PATH="$prefix/include" -DLIBJPEG_LIB_PATH="$prefix/lib/libjpeg.a"
cmake --build build-qpdf -j "$jobs" --target qpdf

mkdir -p "$out/bin"
cp build-qpdf/qpdf/qpdf "$out/bin/qpdf"
strip -x "$out/bin/qpdf"
# Stripping invalidates the linker's ad-hoc signature, which Apple silicon requires.
codesign --force --sign - "$out/bin/qpdf"
cp qpdf-12.4.3/LICENSE.txt qpdf-12.4.3/NOTICE.md "$out/"

qpdf="$out/bin/qpdf"
loads=$(otool -L "$qpdf" | tail -n +2 | awk '{ print $1 }')
for lib in $loads; do
    case "$lib" in
        /usr/lib/* | /System/*) ;;
        *) echo "qpdf loads $lib, outside /usr/lib and /System" >&2; exit 1 ;;
    esac
done
minos=$(otool -l "$qpdf" | awk '$1 == "minos" { print $2; exit }')
case "$minos" in
    1[0-1].* | 12.0) ;;
    *) echo "qpdf has minos $minos, above 12.0" >&2; exit 1 ;;
esac
lipo -archs "$qpdf" | grep -qx "$arch" || { echo "qpdf is not $arch only" >&2; exit 1; }
echo "qpdf: $arch, minos $minos, loads" $loads >&2

# What Lighter runs. An arm64 host runs the x86_64 build through Rosetta when it is installed.
if arch "-$arch" /usr/bin/true 2>/dev/null; then
    smoke=$work/smoke
    mkdir -p "$smoke"
    arch "-$arch" "$qpdf" --version >&2
    # A one-page PDF from qpdf's own test suite.
    cp qpdf-12.4.3/qpdf/qtest/qpdf/minimal.pdf "$smoke/minimal.pdf"
    arch "-$arch" "$qpdf" --check "$smoke/minimal.pdf" >&2
    arch "-$arch" "$qpdf" --encrypt --user-password=u --owner-password=o --bits=256 -- "$smoke/minimal.pdf" "$smoke/locked.pdf"
    arch "-$arch" "$qpdf" --requires-password "$smoke/locked.pdf" || { echo "the locked PDF does not ask for a password" >&2; exit 1; }
    arch "-$arch" "$qpdf" --password=u --decrypt --remove-unreferenced-resources=yes --object-streams=disable \
        --compress-streams=n --decode-level=none "$smoke/locked.pdf" "$smoke/open.pdf"
    arch "-$arch" "$qpdf" --check "$smoke/open.pdf" >&2
else
    echo "this host cannot run $arch code (no Rosetta); the static checks above passed" >&2
fi
rm -rf "$work"
