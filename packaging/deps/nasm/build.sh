#!/bin/sh
# Builds NASM from its pinned release tarball on Linux and macOS build hosts. nasm.us publishes
# no binary that runs on both the manylinux_2_28 container and Apple silicon (its macOS zip has
# no arm64 slice, its Linux build is a Fedora 39 rpm), and the C engines need NASM to build
# x86_64 targets. `cargo xtask fetch-deps` runs this offline in the extracted source.
#
# Usage: build.sh <source dir> <output dir>; needs a C compiler and make.
set -eu

src=$1
out=$2
cd "$src"
jobs=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)
./configure --disable-dependency-tracking --disable-werror
make -j"$jobs" nasm
mkdir -p "$out"
cp nasm "$out/nasm"
"$out/nasm" -v
