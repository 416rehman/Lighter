#!/bin/sh
# Static qpdf for Linux (x86_64, aarch64), built in the digest-pinned manylinux_2_28 image
# without network, so it runs on glibc 2.28 and later and links nothing but glibc
# (docs/DISTRIBUTION.md §4.3.1, §5.6). zlib and libjpeg-turbo are linked in statically, as are
# libstdc++ and libgcc. Crypto is qpdf's native implementation: Lighter only decrypts, checks and
# rewrites PDFs (codec-docs/src/pdf/qpdf.rs). The same inputs give the same bytes.
#
# Usage: build-linux.sh <inputs dir> <output dir>
#   inputs: the [[source]] archives recipe.toml names
#   output: receives bin/qpdf and qpdf's licence files
# Environment: SOURCE_DATE_EPOCH, JOBS (set by `cargo xtask deps build`).
# shellcheck disable=SC2086 # $common is a list of CMake arguments
set -eu

inputs=$1
out=$2
work=/tmp/qpdf-build
prefix=$work/prefix
jobs=${JOBS:-$(nproc)}

rm -rf "$work"
mkdir -p "$work" "$prefix"
cd "$work"
tar xzf "$inputs/zlib-1.4.tar.gz"
tar xzf "$inputs/libjpeg-turbo-3.2.1.tar.gz"
tar xzf "$inputs/qpdf-12.4.3.tar.gz"

case "$(uname -m)" in
    aarch64) page="-Wl,-z,max-page-size=0x10000" ;;
    *) page="" ;;
esac
flags="-O2 -fPIC -ffile-prefix-map=$work=."
export CFLAGS="$flags"
export CXXFLAGS="$flags"
export LDFLAGS="-static-libstdc++ -static-libgcc -Wl,--build-id=sha1 $page"
# Only our static libraries are visible to pkg-config, never the image's.
export PKG_CONFIG_LIBDIR="$prefix/lib/pkgconfig:$prefix/lib64/pkgconfig"
export PKG_CONFIG_PATH=""

# No run path: qpdf loads nothing but glibc, from the system.
common="-DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=$prefix -DCMAKE_INSTALL_LIBDIR=lib -DCMAKE_PREFIX_PATH=$prefix -DCMAKE_SKIP_RPATH=ON"

cmake -S zlib-1.4 -B build-zlib $common -DZLIB_BUILD_SHARED=OFF -DZLIB_BUILD_STATIC=ON -DZLIB_BUILD_TESTING=OFF
cmake --build build-zlib -j "$jobs"
cmake --install build-zlib

cmake -S libjpeg-turbo-3.2.1 -B build-jpeg $common -DENABLE_SHARED=OFF -DENABLE_STATIC=ON \
    -DWITH_TURBOJPEG=OFF -DWITH_SIMD=OFF -DWITH_TOOLS=OFF -DWITH_TESTS=OFF \
    -DBUILD="$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d)"
cmake --build build-jpeg -j "$jobs"
cmake --install build-jpeg

cmake -S qpdf-12.4.3 -B build-qpdf $common -DBUILD_SHARED_LIBS=OFF -DBUILD_STATIC_LIBS=ON \
    -DUSE_IMPLICIT_CRYPTO=OFF -DREQUIRE_CRYPTO_NATIVE=ON -DSTATIC_JPEG=ON \
    -DBUILD_DOC=OFF -DINSTALL_EXAMPLES=OFF
cmake --build build-qpdf -j "$jobs" --target qpdf

mkdir -p "$out/bin"
cp build-qpdf/qpdf/qpdf "$out/bin/qpdf"
strip --strip-all "$out/bin/qpdf"
cp qpdf-12.4.3/LICENSE.txt qpdf-12.4.3/NOTICE.md "$out/"

# The floors the audit enforces, checked where the binary is made.
qpdf="$out/bin/qpdf"
needed=$(readelf -d "$qpdf" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort | tr '\n' ' ')
for lib in $needed; do
    case "$lib" in
        libc.so.6 | libm.so.6 | libgcc_s.so.1 | libdl.so.2 | libpthread.so.0 | librt.so.1 | ld-linux-*) ;;
        *) echo "qpdf needs $lib, outside the glibc allowlist" >&2; exit 1 ;;
    esac
done
glibc=$(readelf -V "$qpdf" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -t. -k1,1n -k2,2n | tail -1)
case "$glibc" in
    2.[0-9] | 2.1[0-9] | 2.2[0-8]) ;;
    *) echo "qpdf needs GLIBC_$glibc, above 2.28" >&2; exit 1 ;;
esac
if readelf -d "$qpdf" | grep -E 'RPATH|RUNPATH' >&2; then
    echo "qpdf has a run path" >&2
    exit 1
fi
if [ "$(uname -m)" = aarch64 ]; then
    for align in $(readelf -lW "$qpdf" | awk '$1 == "LOAD" { print $NF }'); do
        if [ $((align)) -lt 65536 ]; then
            echo "qpdf has a LOAD segment aligned to $align, below 64 KiB" >&2
            exit 1
        fi
    done
fi
echo "qpdf: needs $needed; newest symbol GLIBC_$glibc" >&2

# What Lighter runs: encrypt, detect the password, decrypt, rewrite, check.
smoke=$work/smoke
mkdir -p "$smoke"
"$qpdf" --version >&2
# A one-page PDF from qpdf's own test suite.
cp qpdf-12.4.3/qpdf/qtest/qpdf/minimal.pdf "$smoke/minimal.pdf"
"$qpdf" --check "$smoke/minimal.pdf" >&2
"$qpdf" --encrypt --user-password=u --owner-password=o --bits=256 -- "$smoke/minimal.pdf" "$smoke/locked.pdf"
"$qpdf" --requires-password "$smoke/locked.pdf" || { echo "the locked PDF does not ask for a password" >&2; exit 1; }
"$qpdf" --password=u --decrypt --remove-unreferenced-resources=yes --object-streams=disable \
    --compress-streams=n --decode-level=none "$smoke/locked.pdf" "$smoke/open.pdf"
"$qpdf" --check "$smoke/open.pdf" >&2
rm -rf "$work"
