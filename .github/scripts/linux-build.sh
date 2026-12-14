#!/usr/bin/env bash
# Build on the oldest supported glibc. The host supplies a newer mksquashfs.
set -euo pipefail
arch=$(uname -m)
target="$arch-unknown-linux-gnu"
image=$(python3 - "$target" <<'PY'
import sys, tomllib
with open("packaging/deps/qpdf/recipe.toml","rb") as f:
    print(next(o["image"] for o in tomllib.load(f)["output"] if o["target"] == sys.argv[1]))
PY
)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
export LIGHTER_DEPS_CACHE="${LIGHTER_DEPS_CACHE:-$PWD/target/release-deps}"
mkdir -p "$LIGHTER_DEPS_CACHE" target/{dist,packages}
# A fresh clone can build qpdf before a dependency mirror exists.
if ! cargo xtask fetch-deps --target "$target"; then
    cargo xtask deps build qpdf --target "$target"
    cargo xtask fetch-deps --target "$target"
fi
docker run --rm -i -v "$PWD:/src:ro" -w /src \
    -v "$LIGHTER_DEPS_CACHE:/deps:ro" -e LIGHTER_DEPS_CACHE=/deps \
    -v "$PWD/target/dist:/build/dist" -v "$PWD/target/packages:/build/packages" \
    -e SOURCE_DATE_EPOCH -e GITHUB_SHA -e LIGHTER_REPOSITORY -e CARGO_TARGET_DIR=/build \
    -e GITHUB_REPOSITORY_OWNER_ID -e GITHUB_REPOSITORY_OWNER \
    -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_INCREMENTAL=0 -e TARGET="$target" \
    -e BUILDER="$(id -u):$(id -g)" "$image" bash -seu <<'CONTAINER'
if ! dnf install -y rpm-build; then
    sed -i -E 's|^mirrorlist=|#mirrorlist=|; s|^#[[:space:]]*baseurl=|baseurl=|' /etc/yum.repos.d/almalinux*.repo
    dnf clean all
    dnf --refresh install -y rpm-build
fi
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
source "$HOME/.cargo/env"
cargo fetch --locked
cargo xtask fetch-deps --offline --target "$TARGET"
cargo xtask dist --locked --target "$TARGET"
cargo xtask audit
cargo xtask size-check
cargo xtask package-linux --format tar,deb,rpm --target "$TARGET"
cargo xtask package-oci --target "$TARGET"
chown -R "$BUILDER" /build/packages /build/dist
CONTAINER
cargo xtask package-linux --format appimage --target "$target"
cargo xtask audit
