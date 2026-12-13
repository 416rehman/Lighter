#!/bin/sh
# Collects the source of every library BtbN's FFmpeg-Builds compile into the Windows and Linux
# FFmpeg builds Lighter bundles (GPLv3 §6 corresponding source, docs/DISTRIBUTION.md §5.7).
# It runs the download step (ffbuild_dockerdl, as their download.sh does) of each stage script
# of the pinned FFmpeg-Builds commit that is enabled for one of the builds Lighter bundles or
# may switch to: win64, winarm64, linux64 and linuxarm64 gpl 8.1, and win64 and winarm64
# gpl-shared 8.1 (D7). Each stage pins its git commit or svn revision; version-control folders
# are dropped.
#
# Usage: collect.sh <inputs dir> <output dir>; runs in the digest-pinned Ubuntu image
# recipe.toml names, with network.
set -eu

inputs=$1
out=$2
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    bash ca-certificates curl wget git subversion mercurial xz-utils bzip2 python3 python-is-python3 \
    meson ninja-build cargo autoconf automake libtool autopoint gettext pkgconf make patch >/dev/null
# lame's autoreconf needs autoconf 2.73, which BtbN's base image installs from this package too
# (from Ubuntu "tenacious", whose package index lists the same SHA-512).
curl -fsSL -o /tmp/autoconf.deb https://archive.ubuntu.com/ubuntu/pool/main/a/autoconf/autoconf_2.73-2_all.deb
echo "7708a595b2857bca8bfa4fbbde7d33005dbb0219d0abad305810fce9eaa63270  /tmp/autoconf.deb" | sha256sum -c - >/dev/null
dpkg -i /tmp/autoconf.deb >/dev/null
rm /tmp/autoconf.deb
# svn.xvid.org takes about 15 s per request: a file-by-file checkout outlasts every timeout of
# retry-tool, a bulk update (the whole tree in one response) takes a few minutes.
printf '[global]\nhttp-bulk-updates = yes\n' > /etc/subversion/servers
echo "collecting with: $(git --version), $(svn --version --quiet), $(cargo --version), meson $(meson --version), $(autoconf --version | head -1)"

work=/tmp/ffmpeg-builds
rm -rf "$work"
mkdir -p "$work"
tar xzf "$inputs"/FFmpeg-Builds-*.tar.gz -C "$work"
cd "$work"/FFmpeg-Builds-*
install -m 755 images/base/git-mini-clone.sh /usr/local/bin/git-mini-clone
install -m 755 images/base/retry-tool.sh /usr/local/bin/retry-tool
git config --global advice.detachedHead false
git config --global user.email builder@localhost
git config --global user.name Builder
src=$(pwd)

builds="win64:gpl linux64:gpl winarm64:gpl linuxarm64:gpl win64:gpl-shared winarm64:gpl-shared"
enabled() { # <stage>: enabled in one of $builds, as generate.sh decides
    for build in $builds; do
        if bash -c ". util/vars.sh ${build%%:*} ${build#*:} 8.1 >/dev/null; . util/dl_functions.sh; . '$1'; ffbuild_enabled" 2>/dev/null; then
            return 0
        fi
    done
    return 1
}
# What download.sh runs for one stage: its download commands, in the stage's own context.
cat >"$work/dl-stage.sh" <<'EOF_STAGE'
set -e -o pipefail
shopt -s dotglob
stage=$1
dest=$2
. util/vars.sh dl only >/dev/null
. util/dl_functions.sh
. "$stage"
STG=$(ffbuild_dockerdl)
[ -n "$STG" ] || exit 0
printf '%s\n' "$STG" >"$dest.commands"
cd "$dest"
eval "set -e; $STG"
EOF_STAGE

index="$out/SOURCES.txt"
mkdir -p "$out"
{
    echo "Library sources of BtbN FFmpeg-Builds $(basename "$src"): one folder per stage script enabled"
    echo "in the $builds builds (target:variant) of FFmpeg 8.1, holding what the stage's download"
    echo "step (ffbuild_dockerdl) fetched:"
    echo
} >"$index"

for stage in scripts.d/*.sh scripts.d/*/*.sh; do
    rel=${stage#scripts.d/}
    rel=${rel%.sh}
    if ! enabled "$stage"; then
        echo "-- $rel: not in these builds" >&2
        continue
    fi
    dest="$out/$rel"
    mkdir -p "$dest"
    echo "== $rel" >&2
    bash "$work/dl-stage.sh" "$stage" "$dest"
    if [ ! -f "$dest.commands" ]; then
        rmdir "$dest"
        continue
    fi
    find "$dest" \( -name .git -o -name .svn -o -name .hg \) -prune -exec rm -rf {} +
    {
        echo "$rel:"
        sed 's/^/    /' "$dest.commands"
        echo
    } >>"$index"
    rm "$dest.commands"
done
rm -rf "$work"
